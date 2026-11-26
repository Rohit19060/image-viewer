use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
        mpsc::Sender,
    },
    thread,
    time::Instant,
};

use rayon::prelude::*;
use xxhash_rust::xxh3::Xxh3;

use crate::{
    config, decode, profile,
    scan::{MediaEntry, MediaKind},
};

pub const PHASE_HASHING: u8 = 0;
pub const PHASE_GROUPING: u8 = 1;
pub const PHASE_DONE: u8 = 2;

const SIMILAR_THRESHOLD: u32 = 5;
const HASH_BUFFER_SIZE: usize = 1024 * 1024;
/// Files this small are compared completely during the cheap first pass, so
/// only larger files can ever need a second, full-file read.
const PREFIX_SIZE: usize = 64 * 1024;
/// Duplicate scans walk many files. On a spinning disk, a handful of readers
/// is faster than a large pool because it avoids constant seek thrashing.
const SCAN_THREADS: usize = 3;

const CACHE_MAGIC: &[u8; 8] = b"IVDUPC01";
const CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;
const CACHE_MAX_ENTRIES: usize = 300_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DupeMode {
    Exact,
    Similar,
}

impl DupeMode {
    pub fn label(self) -> &'static str {
        match self {
            DupeMode::Exact => "Exact",
            DupeMode::Similar => "Similar",
        }
    }
}

#[derive(Clone, Debug)]
pub struct DupeFile {
    pub path: PathBuf,
    pub size: u64,
    pub kind: MediaKind,
    pub selected: bool,
}

#[derive(Clone, Debug)]
pub struct DupeGroup {
    pub files: Vec<DupeFile>,
}

#[derive(Debug)]
pub struct DupResult {
    pub groups: Vec<DupeGroup>,
    pub errors: usize,
}

#[derive(Debug)]
pub enum DupEvent {
    Done(DupResult),
    Cancelled,
    Failed(String),
}

pub struct DupProgress {
    pub phase: AtomicU8,
    pub done: AtomicU64,
    pub total: AtomicU64,
    pub canceled: AtomicBool,
    pub started: Instant,
}

impl DupProgress {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            phase: AtomicU8::new(PHASE_HASHING),
            done: AtomicU64::new(0),
            total: AtomicU64::new(0),
            canceled: AtomicBool::new(false),
            started: Instant::now(),
        })
    }

    pub fn phase(&self) -> u8 {
        self.phase.load(Ordering::Relaxed)
    }

    pub fn set_phase(&self, phase: u8) {
        self.phase.store(phase, Ordering::Relaxed);
    }

    pub fn done(&self) -> u64 {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub fn set_total(&self, total: u64) {
        self.total.store(total, Ordering::Relaxed);
    }

    pub fn add_total(&self, amount: u64) {
        self.total.fetch_add(amount, Ordering::Relaxed);
    }

    pub fn add_done(&self, amount: u64) {
        self.done.fetch_add(amount, Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.canceled.load(Ordering::Relaxed)
    }
}

pub fn spawn_dup_scan(
    entries: Vec<MediaEntry>,
    mode: DupeMode,
    progress: Arc<DupProgress>,
    tx: Sender<DupEvent>,
) {
    thread::spawn(move || {
        let started = Instant::now();
        let mut cache = DupeCache::load();
        let result = match mode {
            DupeMode::Exact => scan_exact(&entries, &progress, &mut cache),
            DupeMode::Similar => scan_similar(&entries, &progress, &mut cache),
        };

        match &result {
            Ok(Some(result)) => profile::report_since(
                "duplicates",
                started,
                format_args!(
                    "mode={:?} groups={} errors={}",
                    mode,
                    result.groups.len(),
                    result.errors
                ),
            ),
            Ok(None) => profile::report_since(
                "duplicates-cancelled",
                started,
                format_args!("mode={mode:?}"),
            ),
            Err(error) => profile::report_since(
                "duplicates-failed",
                started,
                format_args!("mode={mode:?}: {error}"),
            ),
        }

        match result {
            Ok(Some(result)) => {
                progress.set_phase(PHASE_DONE);
                // Publish the result before touching the cache file; saving is
                // useful but must never delay the UI.
                let _ = tx.send(DupEvent::Done(result));
                cache.save();
            }
            Ok(None) => {
                let _ = tx.send(DupEvent::Cancelled);
                cache.save();
            }
            Err(error) => {
                let _ = tx.send(DupEvent::Failed(error));
            }
        }
    });
}

fn scan_pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(4)
            .min(config::io_threads(SCAN_THREADS))
            .max(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|index| format!("dupe-scan-{index}"))
            .build()
            .expect("failed to build duplicate scan thread pool")
    })
}

fn scan_exact(
    entries: &[MediaEntry],
    progress: &DupProgress,
    cache: &mut DupeCache,
) -> Result<Option<DupResult>, String> {
    let mut by_size: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        by_size.entry(entry.size).or_default().push(index);
    }

    // Split same-size buckets into three plans:
    // - every file already has a full hash: group without any I/O;
    // - no file has a hash: use the cheap prefix pass, then hash only files
    //   whose prefix collides with another file;
    // - mixed: cached full hashes cannot be compared with a prefix hash, so
    //   read the not-yet-cached files completely.
    let mut cached_final: Vec<(usize, u64)> = Vec::new();
    let mut prefix_indices: Vec<usize> = Vec::new();
    let mut full_indices: Vec<usize> = Vec::new();
    let mut full_cached: Vec<(usize, u64)> = Vec::new();

    for indices in by_size.into_values() {
        if indices.len() < 2 {
            continue;
        }

        let mut cached: Vec<Option<u64>> = Vec::with_capacity(indices.len());
        for &index in &indices {
            cached.push(cache.exact_hash(&entries[index]));
        }

        if cached.iter().all(Option::is_some) {
            for (&index, hash) in indices.iter().zip(cached) {
                if let Some(hash) = hash {
                    cached_final.push((index, hash));
                }
            }
        } else if cached.iter().all(Option::is_none) {
            prefix_indices.extend_from_slice(&indices);
        } else {
            for (&index, hash) in indices.iter().zip(cached) {
                match hash {
                    Some(hash) => full_cached.push((index, hash)),
                    None => full_indices.push(index),
                }
            }
        }
    }

    let prefix_total: u64 = prefix_indices
        .iter()
        .map(|&index| entries[index].size.min(PREFIX_SIZE as u64))
        .sum();
    let full_total: u64 = full_indices
        .iter()
        .map(|&index| entries[index].size)
        .sum();
    progress.set_total(prefix_total + full_total);

    if progress.total() == 0 {
        progress.set_phase(PHASE_GROUPING);
        return Ok(Some(DupResult {
            groups: Vec::new(),
            errors: 0,
        }));
    }

    let prefix_started = Instant::now();
    let prefix_hashes: Vec<(usize, u64)> = if prefix_indices.is_empty() {
        Vec::new()
    } else {
        scan_pool().install(|| {
            prefix_indices
                .par_iter()
                .map_init(
                    || vec![0u8; PREFIX_SIZE],
                    |buffer, &index| {
                        if progress.is_cancelled() {
                            return None;
                        }
                        let length = entries[index].size.min(PREFIX_SIZE as u64) as usize;
                        hash_prefix(&entries[index].path, length, buffer, progress)
                            .map(|hash| (index, hash))
                    },
                )
                .filter_map(|item| item)
                .collect()
        })
    };
    if !prefix_indices.is_empty() {
        profile::report_since(
            "dupes.exact.prefix",
            prefix_started,
            format_args!("{} files, {} bytes", prefix_indices.len(), prefix_total),
        );
    }

    if progress.is_cancelled() {
        return Ok(None);
    }

    let mut prefix_groups: HashMap<(u64, u64), Vec<usize>> = HashMap::new();
    for &(index, hash) in &prefix_hashes {
        prefix_groups
            .entry((entries[index].size, hash))
            .or_default()
            .push(index);
    }

    let mut prefix_final: Vec<(usize, u64)> = Vec::new();
    let mut stage_two: Vec<usize> = Vec::new();
    for ((size, hash), group) in prefix_groups {
        if group.len() < 2 {
            continue;
        }
        if size <= PREFIX_SIZE as u64 {
            // The prefix was the whole file, so this hash is final.
            for index in group {
                prefix_final.push((index, hash));
            }
        } else {
            stage_two.extend(group);
        }
    }

    let stage_two_total: u64 = stage_two
        .iter()
        .map(|&index| entries[index].size)
        .sum();
    progress.add_total(stage_two_total);

    let mut to_hash = full_indices;
    to_hash.extend(stage_two);

    let full_bytes: u64 = to_hash.iter().map(|&index| entries[index].size).sum();
    let full_started = Instant::now();
    let full_hashes: Vec<(usize, u64)> = if to_hash.is_empty() {
        Vec::new()
    } else {
        scan_pool().install(|| {
            to_hash
                .par_iter()
                .map_init(
                    || vec![0u8; HASH_BUFFER_SIZE],
                    |buffer, &index| {
                        if progress.is_cancelled() {
                            return None;
                        }
                        hash_file(&entries[index].path, buffer, progress)
                            .map(|hash| (index, hash))
                    },
                )
                .filter_map(|item| item)
                .collect()
        })
    };
    if !to_hash.is_empty() {
        profile::report_since(
            "dupes.exact.full",
            full_started,
            format_args!("{} files, {} bytes", to_hash.len(), full_bytes),
        );
    }

    if progress.is_cancelled() {
        return Ok(None);
    }

    for &(index, hash) in &prefix_final {
        cache.set_exact(&entries[index], hash);
    }
    for &(index, hash) in &full_hashes {
        cache.set_exact(&entries[index], hash);
    }

    let errors = prefix_indices
        .len()
        .saturating_sub(prefix_hashes.len())
        + to_hash.len().saturating_sub(full_hashes.len());

    progress.set_phase(PHASE_GROUPING);
    let grouping_started = Instant::now();

    let mut all_hashes = cached_final;
    all_hashes.extend(full_cached);
    all_hashes.extend(prefix_final);
    all_hashes.extend(full_hashes);

    let mut by_hash: BTreeMap<(u64, u64), Vec<usize>> = BTreeMap::new();
    for (index, hash) in all_hashes {
        by_hash
            .entry((entries[index].size, hash))
            .or_default()
            .push(index);
    }

    let mut groups: Vec<DupeGroup> = by_hash
        .into_values()
        .filter(|indices| indices.len() > 1)
        .map(|mut indices| {
            indices.sort_by(|&a, &b| entries[a].path.cmp(&entries[b].path));
            DupeGroup {
                files: indices
                    .into_iter()
                    .map(|index| DupeFile {
                        path: entries[index].path.clone(),
                        size: entries[index].size,
                        kind: entries[index].kind,
                        selected: false,
                    })
                    .collect(),
            }
        })
        .collect();

    groups.sort_by(|a, b| wasted_bytes(b).cmp(&wasted_bytes(a)));
    profile::report_since(
        "dupes.exact.group",
        grouping_started,
        format_args!("{} groups", groups.len()),
    );

    Ok(Some(DupResult { groups, errors }))
}

fn hash_prefix(
    path: &Path,
    length: usize,
    buffer: &mut [u8],
    progress: &DupProgress,
) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Xxh3::new();
    let mut remaining = length;

    while remaining > 0 {
        if progress.is_cancelled() {
            return None;
        }
        let chunk = remaining.min(buffer.len());
        let read = file.read(&mut buffer[..chunk]).ok()?;
        if read == 0 {
            // The file shrank after the directory scan.
            return None;
        }
        hasher.update(&buffer[..read]);
        progress.add_done(read as u64);
        remaining -= read;
    }

    Some(hasher.digest())
}

fn hash_file(path: &Path, buffer: &mut [u8], progress: &DupProgress) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Xxh3::new();

    loop {
        if progress.is_cancelled() {
            return None;
        }
        let read = file.read(buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        progress.add_done(read as u64);
    }

    Some(hasher.digest())
}

fn scan_similar(
    entries: &[MediaEntry],
    progress: &DupProgress,
    cache: &mut DupeCache,
) -> Result<Option<DupResult>, String> {
    let image_count = entries
        .iter()
        .filter(|entry| entry.kind == MediaKind::Image)
        .count();
    progress.set_total(image_count as u64);

    let mut hashes: Vec<(usize, u64)> = Vec::with_capacity(image_count);
    let mut pending: Vec<usize> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if entry.kind != MediaKind::Image {
            continue;
        }
        match cache.phash(entry) {
            Some(hash) => {
                progress.add_done(1);
                hashes.push((index, hash));
            }
            None => pending.push(index),
        }
    }

    let decode_started = Instant::now();
    let decoded: Vec<(usize, u64)> = if pending.is_empty() {
        Vec::new()
    } else {
        scan_pool().install(|| {
            pending
                .par_iter()
                .filter_map(|&index| {
                    if progress.is_cancelled() {
                        return None;
                    }
                    let hash = perceptual_hash(&entries[index].path);
                    progress.add_done(1);
                    hash.map(|hash| (index, hash))
                })
                .collect()
        })
    };
    if !pending.is_empty() {
        profile::report_since(
            "dupes.similar.decode",
            decode_started,
            format_args!(
                "{} decoded, {} cached",
                pending.len(),
                hashes.len()
            ),
        );
    }

    if progress.is_cancelled() {
        return Ok(None);
    }

    for &(index, hash) in &decoded {
        cache.set_phash(&entries[index], hash);
    }
    hashes.extend(decoded);

    progress.set_phase(PHASE_GROUPING);
    let grouping_started = Instant::now();

    let hash_by_index: HashMap<usize, u64> = hashes.iter().copied().collect();
    let errors = image_count.saturating_sub(hash_by_index.len());
    let mut buckets: Vec<HashMap<u8, Vec<usize>>> = (0..8).map(|_| HashMap::new()).collect();
    for (&index, &hash) in &hash_by_index {
        for byte_index in 0..8 {
            let byte = ((hash >> (byte_index * 8)) & 0xff) as u8;
            buckets[byte_index].entry(byte).or_default().push(index);
        }
    }

    let mut union_find = UnionFind::new(entries.len());
    for (position, &(index, hash)) in hashes.iter().enumerate() {
        if progress.is_cancelled() && position % 1024 == 0 {
            return Ok(None);
        }

        let mut candidates = Vec::new();
        for byte_index in 0..8 {
            let byte = ((hash >> (byte_index * 8)) & 0xff) as u8;
            if let Some(others) = buckets[byte_index].get(&byte) {
                candidates.extend(others.iter().copied().filter(|&other| other > index));
            }
        }
        candidates.sort_unstable();
        candidates.dedup();

        for other in candidates {
            let Some(&other_hash) = hash_by_index.get(&other) else {
                continue;
            };
            let distance = (hash ^ other_hash).count_ones();
            if distance <= SIMILAR_THRESHOLD {
                union_find.union(index, other);
            }
        }
    }

    if !progress.is_cancelled() {
        profile::report_since(
            "dupes.similar.group",
            grouping_started,
            format_args!("{} hashes", hashes.len()),
        );
    }

    if progress.is_cancelled() {
        return Ok(None);
    }

    let mut roots: HashMap<usize, Vec<usize>> = HashMap::new();
    for &index in hash_by_index.keys() {
        roots.entry(union_find.find(index)).or_default().push(index);
    }

    let mut groups: Vec<DupeGroup> = roots
        .into_values()
        .filter(|indices| indices.len() > 1)
        .map(|mut indices| {
            indices.sort_by(|&a, &b| entries[a].path.cmp(&entries[b].path));
            DupeGroup {
                files: indices
                    .into_iter()
                    .map(|index| DupeFile {
                        path: entries[index].path.clone(),
                        size: entries[index].size,
                        kind: entries[index].kind,
                        selected: false,
                    })
                    .collect(),
            }
        })
        .collect();

    groups.sort_by(|a, b| total_bytes(b).cmp(&total_bytes(a)));

    Ok(Some(DupResult { groups, errors }))
}

fn perceptual_hash(path: &Path) -> Option<u64> {
    // 64px is enough for a 9x8 luminance signature and lets the JPEG fast path
    // decode at 1/8 scale instead of full resolution.
    let image = decode::load_image(path, 64).ok()?;
    let small = image::DynamicImage::ImageRgba8(image)
        .resize_exact(9, 8, image::imageops::FilterType::Triangle)
        .to_luma8();

    let mut hash = 0u64;
    for y in 0..8 {
        for x in 0..8 {
            let left = small.get_pixel(x, y).0[0];
            let right = small.get_pixel(x + 1, y).0[0];
            if left > right {
                hash |= 1u64 << (y * 8 + x);
            }
        }
    }
    Some(hash)
}

fn total_bytes(group: &DupeGroup) -> u64 {
    group.files.iter().map(|file| file.size).sum()
}

fn wasted_bytes(group: &DupeGroup) -> u64 {
    let max_size = group.files.iter().map(|file| file.size).max().unwrap_or(0);
    total_bytes(group).saturating_sub(max_size)
}

#[derive(Clone, Copy, Default)]
struct CacheEntry {
    size: u64,
    modified: u64,
    exact: Option<u64>,
    phash: Option<u64>,
}

/// Hashes persisted between scans. The key includes size and modification
/// time, so an edited file is re-hashed instead of reusing a stale value.
struct DupeCache {
    entries: HashMap<PathBuf, CacheEntry>,
    dirty: bool,
}

impl DupeCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            dirty: false,
        }
    }

    fn load() -> Self {
        let Some(path) = cache_path() else {
            return Self::new();
        };
        let Ok(metadata) = fs::metadata(&path) else {
            return Self::new();
        };
        if metadata.len() > CACHE_MAX_BYTES {
            return Self::new();
        }
        let Ok(bytes) = fs::read(&path) else {
            return Self::new();
        };
        Self::parse(&bytes).unwrap_or_else(Self::new)
    }

    fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < 12 || &bytes[..8] != CACHE_MAGIC {
            return None;
        }
        let count = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        if count > CACHE_MAX_ENTRIES * 4 {
            return None;
        }

        let mut cursor = Cursor::new(&bytes[12..]);
        let mut entries = HashMap::with_capacity(count.min(CACHE_MAX_ENTRIES));
        for _ in 0..count {
            let path_len = read_u32(&mut cursor)? as usize;
            if path_len > 32 * 1024 {
                return None;
            }
            let mut path_bytes = vec![0u8; path_len];
            cursor.read_exact(&mut path_bytes).ok()?;
            let path = PathBuf::from(String::from_utf8_lossy(&path_bytes).into_owned());

            let size = read_u64(&mut cursor)?;
            let modified = read_u64(&mut cursor)?;
            let flags = read_u8(&mut cursor)?;
            let exact = if flags & 1 != 0 {
                Some(read_u64(&mut cursor)?)
            } else {
                None
            };
            let phash = if flags & 2 != 0 {
                Some(read_u64(&mut cursor)?)
            } else {
                None
            };

            entries.insert(
                path,
                CacheEntry {
                    size,
                    modified,
                    exact,
                    phash,
                },
            );
        }

        Some(Self {
            entries,
            dirty: false,
        })
    }

    fn save(&mut self) {
        if !self.dirty {
            return;
        }
        let Some(path) = cache_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }

        if self.entries.len() > CACHE_MAX_ENTRIES {
            let extra: Vec<PathBuf> = self
                .entries
                .keys()
                .skip(CACHE_MAX_ENTRIES)
                .cloned()
                .collect();
            for key in extra {
                self.entries.remove(&key);
            }
        }

        let mut bytes = Vec::with_capacity(12 + self.entries.len() * 80);
        bytes.extend_from_slice(CACHE_MAGIC);
        bytes.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
        for (path, entry) in &self.entries {
            let path_bytes = path.to_string_lossy();
            let path_bytes = path_bytes.as_bytes();
            bytes.extend_from_slice(&(path_bytes.len() as u32).to_le_bytes());
            bytes.extend_from_slice(path_bytes);
            bytes.extend_from_slice(&entry.size.to_le_bytes());
            bytes.extend_from_slice(&entry.modified.to_le_bytes());

            let mut flags = 0u8;
            if entry.exact.is_some() {
                flags |= 1;
            }
            if entry.phash.is_some() {
                flags |= 2;
            }
            bytes.push(flags);
            if let Some(hash) = entry.exact {
                bytes.extend_from_slice(&hash.to_le_bytes());
            }
            if let Some(hash) = entry.phash {
                bytes.extend_from_slice(&hash.to_le_bytes());
            }
        }

        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        if fs::write(&temp, &bytes).is_err() {
            let _ = fs::remove_file(&temp);
            return;
        }
        if fs::rename(&temp, &path).is_err() {
            let _ = fs::remove_file(&path);
            let _ = fs::rename(&temp, &path);
        }
        self.dirty = false;
    }

    fn exact_hash(&self, entry: &MediaEntry) -> Option<u64> {
        let cached = self.entries.get(entry.path.as_path())?;
        if cached.size == entry.size && cached.modified == entry.modified {
            cached.exact
        } else {
            None
        }
    }

    fn phash(&self, entry: &MediaEntry) -> Option<u64> {
        let cached = self.entries.get(entry.path.as_path())?;
        if cached.size == entry.size && cached.modified == entry.modified {
            cached.phash
        } else {
            None
        }
    }

    fn set_exact(&mut self, entry: &MediaEntry, hash: u64) {
        let changed = {
            let cached = self.entry_mut(entry);
            if cached.exact == Some(hash) {
                false
            } else {
                cached.exact = Some(hash);
                true
            }
        };
        if changed {
            self.dirty = true;
        }
    }

    fn set_phash(&mut self, entry: &MediaEntry, hash: u64) {
        let changed = {
            let cached = self.entry_mut(entry);
            if cached.phash == Some(hash) {
                false
            } else {
                cached.phash = Some(hash);
                true
            }
        };
        if changed {
            self.dirty = true;
        }
    }

    fn entry_mut(&mut self, entry: &MediaEntry) -> &mut CacheEntry {
        let cached = self.entries.entry(entry.path.clone()).or_default();
        if cached.size != entry.size || cached.modified != entry.modified {
            *cached = CacheEntry {
                size: entry.size,
                modified: entry.modified,
                ..Default::default()
            };
        }
        cached
    }
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Some(base.join("image-viewer").join("dupe-cache.bin"))
}

fn read_u8(cursor: &mut Cursor<&[u8]>) -> Option<u8> {
    let mut bytes = [0u8; 1];
    cursor.read_exact(&mut bytes).ok()?;
    Some(bytes[0])
}

fn read_u32(cursor: &mut Cursor<&[u8]>) -> Option<u32> {
    let mut bytes = [0u8; 4];
    cursor.read_exact(&mut bytes).ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u64(cursor: &mut Cursor<&[u8]>) -> Option<u64> {
    let mut bytes = [0u8; 8];
    cursor.read_exact(&mut bytes).ok()?;
    Some(u64::from_le_bytes(bytes))
}

struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    fn new(size: usize) -> Self {
        Self {
            parent: (0..size).collect(),
            rank: vec![0; size],
        }
    }

    fn find(&self, mut index: usize) -> usize {
        while self.parent[index] != index {
            index = self.parent[index];
        }
        index
    }

    fn union(&mut self, a: usize, b: usize) {
        let mut root_a = self.find(a);
        let mut root_b = self.find(b);
        if root_a == root_b {
            return;
        }
        if self.rank[root_a] < self.rank[root_b] {
            std::mem::swap(&mut root_a, &mut root_b);
        }
        self.parent[root_b] = root_a;
        if self.rank[root_a] == self.rank[root_b] {
            self.rank[root_a] += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_find_groups_transitively() {
        let mut uf = UnionFind::new(5);
        uf.union(0, 1);
        uf.union(1, 2);
        uf.union(3, 4);
        assert_eq!(uf.find(0), uf.find(2));
        assert_eq!(uf.find(3), uf.find(4));
        assert_ne!(uf.find(0), uf.find(3));
    }

    #[test]
    fn hamming_distance_works() {
        assert_eq!((0b1010u64 ^ 0b1000u64).count_ones(), 1);
        assert_eq!((0b1010u64 ^ 0b0101u64).count_ones(), 4);
    }

    #[test]
    fn cache_round_trips_hashes_and_invalidates_on_metadata_change() {
        let mut cache = DupeCache::new();
        let entry = MediaEntry {
            path: PathBuf::from(r"D:\Pictures\one.jpg"),
            size: 1234,
            modified: 99,
            kind: MediaKind::Image,
            date_taken: 0,
            date_source: "modified",
            lat: None,
            lon: None,
            description: None,
        };

        cache.set_exact(&entry, 0x1234);
        cache.set_phash(&entry, 0x5678);
        assert_eq!(cache.exact_hash(&entry), Some(0x1234));
        assert_eq!(cache.phash(&entry), Some(0x5678));

        let edited = MediaEntry {
            modified: 100,
            ..entry.clone()
        };
        assert_eq!(cache.exact_hash(&edited), None);
        assert_eq!(cache.phash(&edited), None);

        cache.set_phash(&edited, 0x9999);
        assert_eq!(cache.exact_hash(&edited), None);
        assert_eq!(cache.phash(&edited), Some(0x9999));
    }
}
