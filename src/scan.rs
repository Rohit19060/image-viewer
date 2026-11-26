use std::{
    collections::{BTreeMap, HashMap},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    sync::mpsc::Sender,
    thread,
    time::{Instant, UNIX_EPOCH},
};

use image::ImageFormat;
use walkdir::WalkDir;

use crate::{metadata, profile};

/// Image formats that need a dedicated decoder before the `image` crate can
/// hand the pixels back.
const EXTRA_IMAGE_EXTENSIONS: &[&str] = &["heic", "heif", "dng"];

/// Container formats that are treated as media and shown in the gallery.
/// Thumbnails come from the Windows shell; clicking opens the default player.
const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mov", "m4v", "avi", "mkv", "webm", "wmv", "mpg", "mpeg", "3gp", "flv", "ts", "mts",
    "m2ts",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

#[derive(Clone, Debug)]
pub struct MediaEntry {
    pub path: PathBuf,
    pub size: u64,
    /// Modification time in nanoseconds since the Unix epoch, or `0` when the
    /// filesystem does not expose one. Used as part of duplicate-hash cache
    /// keys so edited files are re-hashed.
    pub modified: u64,
    pub kind: MediaKind,
    /// Organizer metadata: unix seconds, EXIF first, mtime as fallback.
    pub date_taken: i64,
    pub date_source: &'static str,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub description: Option<String>,
}

#[derive(Clone, Debug)]
pub struct FolderNode {
    pub path: PathBuf,
    pub label: String,
    pub depth: usize,
    pub count: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ScanStats {
    /// Every regular file that was visited, including unsupported types.
    pub total_files: usize,
    pub images: usize,
    pub videos: usize,
    pub errors: usize,
    /// Unsupported files grouped by lower-case extension.
    pub skipped: BTreeMap<String, usize>,
}

impl ScanStats {
    pub fn skipped_total(&self) -> usize {
        self.skipped.values().sum()
    }
}

#[derive(Debug)]
pub struct ScanResult {
    pub entries: Vec<MediaEntry>,
    pub folders: Vec<FolderNode>,
    pub stats: ScanStats,
}

#[derive(Debug)]
pub enum ScanEvent {
    Progress(usize),
    Done(ScanResult),
}

/// Classify a path by its extension. Returns `None` for files the app cannot
/// display.
pub fn kind_for_path(path: &Path) -> Option<MediaKind> {
    let extension = path.extension()?.to_str()?;
    if VIDEO_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
    {
        Some(MediaKind::Video)
    } else if EXTRA_IMAGE_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        || ImageFormat::from_extension(extension).is_some_and(|format| format.can_read())
    {
        Some(MediaKind::Image)
    } else {
        None
    }
}

fn extension_key(path: &Path) -> String {
    path.extension()
        .and_then(OsStr::to_str)
        .map(|extension| extension.to_ascii_lowercase())
        .unwrap_or_else(|| "(no extension)".to_string())
}

fn skip_dir(name: &OsStr) -> bool {
    matches!(
        name.to_str(),
        Some("$RECYCLE.BIN" | "System Volume Information" | ".image-viewer")
    )
}

pub fn build_folders(root: &Path, entries: &[MediaEntry]) -> Vec<FolderNode> {
    // Borrow directory paths from the entries instead of allocating a fresh
    // PathBuf for every ancestor of every file.
    let mut counts: HashMap<&Path, usize> = HashMap::new();
    for entry in entries {
        for dir in entry.path.ancestors().skip(1) {
            if dir == root || !dir.starts_with(root) {
                break;
            }
            *counts.entry(dir).or_insert(0) += 1;
        }
    }

    let mut folders: Vec<FolderNode> = counts
        .into_iter()
        .map(|(path, count)| {
            let label = path
                .file_name()
                .unwrap_or_else(|| path.as_os_str())
                .to_string_lossy()
                .into_owned();
            let depth = path
                .strip_prefix(root)
                .map(|relative| relative.components().count())
                .unwrap_or(1);
            FolderNode {
                path: path.to_path_buf(),
                label,
                depth,
                count,
            }
        })
        .collect();

    folders.sort_by(|a, b| a.path.cmp(&b.path));
    folders
}

pub fn spawn_scan(root: PathBuf, tx: Sender<ScanEvent>) {
    thread::spawn(move || {
        let started = Instant::now();
        let root = root.canonicalize().unwrap_or(root);
        let mut entries = Vec::new();
        let mut stats = ScanStats::default();
        let mut last_progress = Instant::now();

        for item in WalkDir::new(&root)
            .into_iter()
            .filter_entry(|entry| entry.depth() == 0 || !skip_dir(entry.file_name()))
        {
            let entry = match item {
                Ok(entry) => entry,
                Err(_) => {
                    stats.errors += 1;
                    continue;
                }
            };

            if !entry.file_type().is_file() {
                continue;
            }

            stats.total_files += 1;
            let now = Instant::now();
            if now.duration_since(last_progress).as_millis() >= 50 {
                let _ = tx.send(ScanEvent::Progress(stats.total_files));
                last_progress = now;
            }

            let Some(kind) = kind_for_path(entry.path()) else {
                *stats
                    .skipped
                    .entry(extension_key(entry.path()))
                    .or_insert(0) += 1;
                continue;
            };

            match fs::metadata(entry.path()) {
                Ok(metadata) => {
                    match kind {
                        MediaKind::Image => stats.images += 1,
                        MediaKind::Video => stats.videos += 1,
                    }
                    let modified = metadata
                        .modified()
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .map(|duration| duration.as_nanos() as u64)
                        .unwrap_or(0);
                    // The folder walk stays fast; EXIF is read by the async
                    // metadata worker after the entries are on screen.
                    let details = metadata::fallback(modified);
                    entries.push(MediaEntry {
                        path: entry.path().to_path_buf(),
                        size: metadata.len(),
                        modified,
                        kind,
                        date_taken: details.date_taken,
                        date_source: details.date_source,
                        lat: details.lat,
                        lon: details.lon,
                        description: details.description,
                    });
                }
                Err(_) => stats.errors += 1,
            }
        }

        // Sorting with a fresh lowercase String for every comparison would
        // allocate millions of times for a 60k-image library. Compute each key
        // once instead.
        entries.sort_by_cached_key(|entry| {
            let name = entry
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            (name, entry.path.clone())
        });

        let folders = build_folders(&root, &entries);

        profile::report_since(
            "scan",
            started,
            format_args!(
                "{} entries, {} folders, {} files visited, {} errors",
                entries.len(),
                folders.len(),
                stats.total_files,
                stats.errors
            ),
        );

        let _ = tx.send(ScanEvent::Done(ScanResult {
            entries,
            folders,
            stats,
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_common_media() {
        assert_eq!(
            kind_for_path(Path::new("photo.JPG")),
            Some(MediaKind::Image)
        );
        assert_eq!(kind_for_path(Path::new("clip.mp4")), Some(MediaKind::Video));
        assert_eq!(
            kind_for_path(Path::new("phone.HEIC")),
            Some(MediaKind::Image)
        );
        assert_eq!(
            kind_for_path(Path::new("negative.dng")),
            Some(MediaKind::Image)
        );
        assert_eq!(kind_for_path(Path::new("notes.txt")), None);
    }

    #[test]
    fn folders_are_preorder_with_recursive_counts() {
        let root = PathBuf::from(r"D:\Pictures");
        let entry = |path: PathBuf, kind: MediaKind| MediaEntry {
            path,
            size: 1,
            modified: 0,
            kind,
            date_taken: 0,
            date_source: "modified",
            lat: None,
            lon: None,
            description: None,
        };
        let entries = vec![
            entry(root.join("A").join("one.jpg"), MediaKind::Image),
            entry(root.join("A").join("B").join("two.jpg"), MediaKind::Image),
            entry(root.join("C").join("clip.mp4"), MediaKind::Video),
        ];

        let folders = build_folders(&root, &entries);
        let labels: Vec<_> = folders
            .iter()
            .map(|folder| (folder.label.as_str(), folder.depth, folder.count))
            .collect();

        assert_eq!(labels, vec![("A", 1, 2), ("B", 2, 1), ("C", 1, 1)]);
    }
}
