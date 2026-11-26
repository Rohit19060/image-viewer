use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{Sender, channel},
    },
    thread,
    time::{Instant, UNIX_EPOCH},
};

use gpui::RenderImage;
use image::{DynamicImage, Frame, ImageFormat, ImageReader, RgbaImage, imageops};
use smallvec::smallvec;
use xxhash_rust::xxh3::xxh3_64;

use crate::{decode, profile};

const MAX_PENDING: usize = 96;
pub const THUMB_SIZE: u32 = 256;
/// Bump whenever thumbnail decoding changes so previously cached images,
/// which may have been encoded with the wrong colors, are never reused.
const THUMB_CACHE_VERSION: u32 = 3;
static DISK_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct ThumbRequest {
    pub path: PathBuf,
    pub max: u32,
    pub generation: u64,
}

#[derive(Debug)]
pub enum ThumbResult {
    Ready {
        path: PathBuf,
        generation: u64,
        image: Arc<RenderImage>,
    },
    Failed {
        path: PathBuf,
        generation: u64,
        _error: String,
    },
}

#[derive(Clone, Debug)]
pub struct PreviewRequest {
    pub path: PathBuf,
    pub max: u32,
    pub token: u64,
}

#[derive(Debug)]
pub enum PreviewResult {
    Ready { token: u64, image: Arc<RenderImage> },
    Failed { token: u64, _error: String },
}

#[derive(Default)]
pub struct ThumbCache {
    images: HashMap<PathBuf, (Arc<RenderImage>, u64)>,
    failed: HashSet<PathBuf>,
    pending: HashSet<PathBuf>,
    tick: u64,
    max_items: usize,
}

impl ThumbCache {
    pub fn new(max_items: usize) -> Self {
        Self {
            images: HashMap::with_capacity(max_items),
            failed: HashSet::new(),
            pending: HashSet::new(),
            tick: 0,
            max_items,
        }
    }

    pub fn get(&mut self, path: &PathBuf) -> Option<Arc<RenderImage>> {
        let entry = self.images.get_mut(path)?;
        self.tick += 1;
        entry.1 = self.tick;
        Some(Arc::clone(&entry.0))
    }

    pub fn is_failed(&self, path: &PathBuf) -> bool {
        self.failed.contains(path)
    }

    /// Whether any thumbnail decode is still in flight.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// returns true when a new decode was actually queued.
    pub fn request(&mut self, path: PathBuf, generation: u64, tx: &Sender<ThumbRequest>) -> bool {
        if self.images.contains_key(&path)
            || self.failed.contains(&path)
            || self.pending.contains(&path)
        {
            return false;
        }
        if self.pending.len() >= MAX_PENDING {
            return false;
        }

        self.pending.insert(path.clone());
        let _ = tx.send(ThumbRequest {
            path,
            max: THUMB_SIZE,
            generation,
        });
        true
    }

    pub fn insert(&mut self, path: PathBuf, image: Arc<RenderImage>) {
        self.pending.remove(&path);
        self.failed.remove(&path);
        self.tick += 1;
        self.images.insert(path, (image, self.tick));

        while self.images.len() > self.max_items {
            let Some(oldest) = self
                .images
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(path, _)| path.clone())
            else {
                break;
            };
            self.images.remove(&oldest);
        }
    }

    pub fn mark_failed(&mut self, path: PathBuf) {
        self.pending.remove(&path);
        self.failed.insert(path);
    }

    pub fn remove(&mut self, path: &PathBuf) {
        self.images.remove(path);
        self.failed.remove(path);
        self.pending.remove(path);
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.failed.clear();
        self.pending.clear();
    }
}

/// Small JPEG thumbnails kept on disk so a folder (or the whole app) can be
/// reopened without decoding every original file again.
#[derive(Clone, Debug)]
struct DiskThumbCache {
    dir: PathBuf,
}

impl DiskThumbCache {
    fn new() -> Self {
        let dir = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("image-viewer")
            .join("thumbs");
        let _ = fs::create_dir_all(&dir);
        Self { dir }
    }

    fn file_for(&self, path: &Path) -> Option<PathBuf> {
        let metadata = fs::metadata(path).ok()?;
        let modified = metadata
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some(
            self.dir
                .join(thumb_filename(path, metadata.len(), modified)),
        )
    }

    fn load(&self, path: &Path) -> Option<RgbaImage> {
        let file = self.file_for(path)?;
        let image = ImageReader::open(file)
            .ok()?
            .with_guessed_format()
            .ok()?
            .decode()
            .ok()?
            .into_rgba8();

        if image.width() <= THUMB_SIZE && image.height() <= THUMB_SIZE {
            Some(image)
        } else {
            Some(imageops::thumbnail(&image, THUMB_SIZE, THUMB_SIZE))
        }
    }

    fn store(&self, path: &Path, image: &RgbaImage) {
        let Some(file) = self.file_for(path) else {
            return;
        };
        let sequence = DISK_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp = file.with_extension(format!("tmp-{}-{sequence}", std::process::id()));
        let dynamic = DynamicImage::ImageRgba8(image.clone());
        if dynamic.save_with_format(&temp, ImageFormat::Jpeg).is_err() {
            let _ = fs::remove_file(&temp);
            return;
        }

        if fs::rename(&temp, &file).is_err() {
            let _ = fs::remove_file(&file);
            let _ = fs::rename(&temp, &file);
        }
    }
}

/// Stable disk-cache name for a file version. Includes size and modification
/// time so edited files cannot reuse a stale thumbnail.
fn thumb_filename(path: &Path, len: u64, modified_nanos: u128) -> String {
    // Scan paths are already absolute. `canonicalize` used to add a syscall per
    // thumbnail (and another metadata lookup) without changing the key, so use
    // the path we were given directly.
    let normalized = path.to_string_lossy().to_lowercase();
    let key = format!("{normalized}|{len}|{modified_nanos}|{THUMB_SIZE}|v{THUMB_CACHE_VERSION}");
    format!("{:016x}.jpg", xxh3_64(key.as_bytes()))
}

pub fn spawn_thumb_workers(count: usize, result_tx: Sender<ThumbResult>) -> Sender<ThumbRequest> {
    let (request_tx, request_rx) = channel();
    let request_rx = Arc::new(Mutex::new(request_rx));
    let disk_cache = Arc::new(DiskThumbCache::new());

    for _ in 0..count {
        let receiver = Arc::clone(&request_rx);
        let sender = result_tx.clone();
        let disk_cache = Arc::clone(&disk_cache);

        thread::spawn(move || {
            loop {
                let request = {
                    let guard = match receiver.lock() {
                        Ok(guard) => guard,
                        Err(_) => break,
                    };
                    guard.recv()
                };

                match request {
                    Ok(request) => {
                        let (result, store) = decode_thumbnail(&request, &disk_cache);
                        // Hand the image to the UI before writing the disk
                        // cache: a JPEG encode plus rename should never delay
                        // the thumbnail appearing on screen.
                        if sender.send(result).is_err() {
                            break;
                        }
                        if let Some(image) = store {
                            disk_cache.store(&request.path, &image);
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    request_tx
}

/// Decode one large preview off the UI thread. Each request gets its own
/// thread so a fast click through the gallery never queues stale previews
/// behind each other.
pub fn spawn_preview_decode(request: PreviewRequest, result_tx: Sender<PreviewResult>) {
    thread::spawn(move || {
        let started = Instant::now();
        let decoded = decode::load_image(&request.path, request.max);
        match &decoded {
            Ok(image) => profile::report_since(
                "preview",
                started,
                format_args!(
                    "{}x{} (max {}) {}",
                    image.width(),
                    image.height(),
                    request.max,
                    request.path.display()
                ),
            ),
            Err(error) => profile::report_since(
                "preview-failed",
                started,
                format_args!("{}: {error}", request.path.display()),
            ),
        }

        let result = match decoded {
            Ok(image) => PreviewResult::Ready {
                token: request.token,
                image: to_render_image(image),
            },
            Err(error) => PreviewResult::Failed {
                token: request.token,
                _error: error,
            },
        };
        let _ = result_tx.send(result);
    });
}

fn decode_thumbnail(
    request: &ThumbRequest,
    disk_cache: &DiskThumbCache,
) -> (ThumbResult, Option<RgbaImage>) {
    let path = request.path.clone();
    let generation = request.generation;
    let started = Instant::now();

    let cached = disk_cache.load(&path);
    let cache_hit = cached.is_some();
    let decoded = match cached {
        Some(image) => Ok((image, None)),
        None => match decode::load_thumbnail(&path, request.max) {
            Ok(image) => {
                // Keep one copy for the disk cache and hand the other to GPUI.
                // A 256px RGBA copy is tiny compared with the decode itself.
                let store = image.clone();
                Ok((image, Some(store)))
            }
            Err(error) => Err(error),
        },
    };

    match &decoded {
        Ok((image, _)) => profile::report_since(
            "thumbnail",
            started,
            format_args!(
                "{}x{} {} cache={}",
                image.width(),
                image.height(),
                path.display(),
                if cache_hit { "disk" } else { "decode" }
            ),
        ),
        Err(error) => profile::report_since(
            "thumbnail-failed",
            started,
            format_args!("{}: {error}", path.display()),
        ),
    }

    match decoded {
        Ok((image, store)) => (
            ThumbResult::Ready {
                path,
                generation,
                image: to_render_image(image),
            },
            store,
        ),
        Err(error) => (
            ThumbResult::Failed {
                path,
                generation,
                _error: error,
            },
            None,
        ),
    }
}

fn to_render_image(mut image: RgbaImage) -> Arc<RenderImage> {
    // GPUI stores images in BGRA order.
    for pixel in image.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let frame = Frame::new(image);
    Arc::new(RenderImage::new(smallvec![frame]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_cache_key_includes_version() {
        let path = Path::new("C:/Photos/Example.JPG");
        let first = thumb_filename(path, 100, 1_700_000_000_000_000_000);
        let same = thumb_filename(path, 100, 1_700_000_000_000_000_000);
        let resized = thumb_filename(path, 101, 1_700_000_000_000_000_000);
        let edited = thumb_filename(path, 100, 1_700_000_001_000_000_000);
        let renamed = thumb_filename(
            Path::new("C:/Photos/Other.JPG"),
            100,
            1_700_000_000_000_000_000,
        );

        assert_eq!(first, same);
        assert_ne!(first, resized);
        assert_ne!(first, edited);
        assert_ne!(first, renamed);
        assert!(first.ends_with(".jpg"));
    }
}
