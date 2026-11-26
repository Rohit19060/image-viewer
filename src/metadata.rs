//! Header-only metadata reads used by the organizer.
//!
//! Reads are deliberately bounded: JPEG APP1 segments are parsed from a small
//! header prefix, HEIF/TIFF containers are capped so a 100 MB DNG can never be
//! read just to find its EXIF block. When a file has no usable EXIF the file
//! modification time is used instead, so every image still lands in a group.

use std::{
    collections::HashMap,
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::Sender,
    },
    thread,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use exif::{In, Reader, Tag, Value};
use rayon::prelude::*;

use crate::{config, db::CachedMetadata, profile, scan::MediaEntry};

const JPEG_HEADER_LIMIT: u64 = 256 * 1024;
const TIFF_HEADER_LIMIT: u64 = 1024 * 1024;
const METADATA_THREADS: usize = 4;
const BATCH_SIZE: usize = 64;

#[derive(Clone, Debug)]
pub struct MediaMetadata {
    /// Unix seconds. Always set: falls back to the file modification time.
    pub date_taken: i64,
    /// `"exif"` when the date came from the camera, `"modified"` otherwise.
    pub date_source: &'static str,
    pub lat: Option<f64>,
    pub lon: Option<f64>,
    pub description: Option<String>,
}

/// Cheap fallback used by the initial folder walk; no file is opened.
pub fn fallback(modified_nanos: u64) -> MediaMetadata {
    let date_taken = if modified_nanos > 0 {
        (modified_nanos / 1_000_000_000) as i64
    } else {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(0)
    };
    MediaMetadata {
        date_taken,
        date_source: "modified",
        lat: None,
        lon: None,
        description: None,
    }
}

pub fn read(path: &Path, modified_nanos: u64) -> MediaMetadata {
    let mut result = fallback(modified_nanos);
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();

    let parsed = match extension.as_str() {
        "jpg" | "jpeg" => jpeg_exif_payload(path).and_then(exif_from_raw),
        "heic" | "heif" | "avif" | "tif" | "tiff" | "dng" => bounded_exif(path),
        // Videos and unsupported files cannot contain EXIF; don't even open them.
        _ => None,
    };

    let Some(exif) = parsed else {
        return result;
    };
    apply_exif(&mut result, &exif);
    result
}

fn exif_from_raw(payload: Vec<u8>) -> Option<exif::Exif> {
    Reader::new()
        .continue_on_error(true)
        .read_raw(payload)
        .or_else(|error| error.distill_partial_result(|_| {}))
        .ok()
}

fn bounded_exif(path: &Path) -> Option<exif::Exif> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file).take(TIFF_HEADER_LIMIT);
    Reader::new()
        .continue_on_error(true)
        .read_from_container(&mut reader)
        .or_else(|error| error.distill_partial_result(|_| {}))
        .ok()
}

/// Read only JPEG marker segments until the APP1 Exif block is found. Unlike
/// the generic container reader this never walks into compressed image data.
fn jpeg_exif_payload(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(JPEG_HEADER_LIMIT).read_to_end(&mut bytes).ok()?;
    if bytes.len() < 2 || bytes[0] != 0xFF || bytes[1] != 0xD8 {
        return None;
    }

    let mut position = 2usize;
    while position < bytes.len() {
        while position < bytes.len() && bytes[position] != 0xFF {
            position += 1;
        }
        if position >= bytes.len() {
            return None;
        }
        while position < bytes.len() && bytes[position] == 0xFF {
            position += 1;
        }
        if position >= bytes.len() {
            return None;
        }
        let code = bytes[position];
        position += 1;
        match code {
            0x01 | 0xD0..=0xD7 => continue,
            0xD8 | 0xD9 | 0xDA => return None,
            _ => {}
        }

        if position + 2 > bytes.len() {
            return None;
        }
        let length = u16::from_be_bytes([bytes[position], bytes[position + 1]]) as usize;
        if length < 2 {
            return None;
        }
        position += 2;
        let payload_length = length - 2;
        if payload_length > bytes.len().saturating_sub(position) {
            return None;
        }
        let payload = &bytes[position..position + payload_length];
        if code == 0xE1 && payload.starts_with(b"Exif\0\0") {
            return Some(payload[6..].to_vec());
        }
        position += payload_length;
    }
    None
}

fn apply_exif(result: &mut MediaMetadata, exif: &exif::Exif) {
    for tag in [Tag::DateTimeOriginal, Tag::DateTimeDigitized, Tag::DateTime] {
        if let Some(seconds) = exif
            .get_field(tag, In::PRIMARY)
            .and_then(|field| match &field.value {
                Value::Ascii(bytes) => bytes.first().and_then(|value| parse_exif_date(value)),
                _ => None,
            })
        {
            result.date_taken = seconds;
            result.date_source = "exif";
            break;
        }
    }

    if let Some(field) = exif.get_field(Tag::ImageDescription, In::PRIMARY) {
        if let Value::Ascii(bytes) = &field.value {
            if let Some(text) = bytes.first() {
                let text = String::from_utf8_lossy(text)
                    .trim_matches(|character: char| {
                        character == '\0' || character.is_whitespace()
                    })
                    .to_string();
                if !text.is_empty() {
                    result.description = Some(text);
                }
            }
        }
    }

    let latitude = exif
        .get_field(Tag::GPSLatitude, In::PRIMARY)
        .and_then(|field| dms_to_degrees(&field.value));
    let longitude = exif
        .get_field(Tag::GPSLongitude, In::PRIMARY)
        .and_then(|field| dms_to_degrees(&field.value));
    let lat_ref = exif
        .get_field(Tag::GPSLatitudeRef, In::PRIMARY)
        .and_then(|field| ascii_first(&field.value));
    let lon_ref = exif
        .get_field(Tag::GPSLongitudeRef, In::PRIMARY)
        .and_then(|field| ascii_first(&field.value));

    if let (Some(lat), Some(lon)) = (latitude, longitude) {
        result.lat = Some(if lat_ref.as_deref() == Some("S") { -lat } else { lat });
        result.lon = Some(if lon_ref.as_deref() == Some("W") { -lon } else { lon });
    }
}

fn ascii_first(value: &Value) -> Option<String> {
    match value {
        Value::Ascii(bytes) => bytes
            .first()
            .map(|text| String::from_utf8_lossy(text).trim().to_string()),
        Value::Undefined(bytes, _) => Some(String::from_utf8_lossy(bytes).trim().to_string()),
        _ => None,
    }
}

fn dms_to_degrees(value: &Value) -> Option<f64> {
    match value {
        Value::Rational(parts) if parts.len() == 3 => {
            let part = |index: usize| -> Option<f64> {
                let rational = parts.get(index)?;
                if rational.denom == 0 {
                    return None;
                }
                Some(rational.num as f64 / rational.denom as f64)
            };
            Some(part(0)? + part(1)? / 60.0 + part(2)? / 3600.0)
        }
        Value::Float(parts) if parts.len() == 3 => {
            Some(parts[0] as f64 + parts[1] as f64 / 60.0 + parts[2] as f64 / 3600.0)
        }
        _ => None,
    }
}

/// EXIF dates look like `2024:07:14 15:04:05`. Timezone offsets are ignored
/// (grouping by calendar day is unaffected for local photo libraries).
fn parse_exif_date(bytes: &[u8]) -> Option<i64> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.len() < 19 {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i64> {
        text.get(range)?.parse().ok()
    };
    let year = number(0..4)?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || hour > 23 || minute > 59 {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second)
}

/// Days since 1970-01-01 from a proleptic Gregorian calendar date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let adjusted_year = year - if month <= 2 { 1 } else { 0 };
    let era = if adjusted_year >= 0 {
        adjusted_year
    } else {
        adjusted_year - 399
    } / 400;
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

pub struct MetadataProgress {
    done: AtomicUsize,
    total: AtomicUsize,
    canceled: AtomicBool,
}

impl MetadataProgress {
    pub fn new(total: usize) -> Arc<Self> {
        Arc::new(Self {
            done: AtomicUsize::new(0),
            total: AtomicUsize::new(total),
            canceled: AtomicBool::new(false),
        })
    }

    pub fn done(&self) -> usize {
        self.done.load(Ordering::Relaxed)
    }

    pub fn total(&self) -> usize {
        self.total.load(Ordering::Relaxed)
    }

    pub fn add_done(&self, amount: usize) -> usize {
        self.done.fetch_add(amount, Ordering::Relaxed) + amount
    }

    pub fn cancel(&self) {
        self.canceled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.canceled.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
pub enum MetadataEvent {
    Progress { done: usize, total: usize },
    Ready { updates: Vec<(PathBuf, MediaMetadata)> },
    Done,
    Cancelled,
    Failed(String),
}

/// Enrich already-scanned entries in bounded batches. Files whose fingerprint
/// matches the cached SQLite row are skipped entirely, so Refresh is cheap.
pub fn spawn_metadata_index(
    entries: Vec<MediaEntry>,
    cache: HashMap<PathBuf, CachedMetadata>,
    progress: Arc<MetadataProgress>,
    tx: Sender<MetadataEvent>,
) {
    thread::spawn(move || {
        let started = Instant::now();
        let threads = config::io_threads(METADATA_THREADS).max(1);
        let pool = match rayon::ThreadPoolBuilder::new().num_threads(threads).build() {
            Ok(pool) => pool,
            Err(error) => {
                let _ = tx.send(MetadataEvent::Failed(error.to_string()));
                return;
            }
        };

        pool.install(|| {
            entries.par_chunks(BATCH_SIZE).for_each(|chunk| {
                if progress.is_cancelled() {
                    return;
                }
                let mut updates = Vec::with_capacity(chunk.len());
                for entry in chunk {
                    let cached = cache.get(&entry.path).filter(|cached| {
                        cached.size == entry.size as i64 && cached.modified == entry.modified as i64
                    });
                    let details = match cached {
                        Some(cached) => MediaMetadata {
                            date_taken: cached.date_taken,
                            date_source: if cached.date_source == "exif" {
                                "exif"
                            } else {
                                "modified"
                            },
                            lat: cached.lat,
                            lon: cached.lon,
                            description: cached.description.clone(),
                        },
                        None => read(&entry.path, entry.modified),
                    };
                    updates.push((entry.path.clone(), details));
                }
                let done = progress.add_done(updates.len());
                let total = progress.total();
                let _ = tx.send(MetadataEvent::Progress { done, total });
                let _ = tx.send(MetadataEvent::Ready { updates });
            });
        });

        let cancelled = progress.is_cancelled();
        profile::report_since(
            "metadata",
            started,
            format_args!("{} files, cancelled={cancelled}", progress.done()),
        );
        if cancelled {
            let _ = tx.send(MetadataEvent::Cancelled);
        } else {
            let _ = tx.send(MetadataEvent::Done);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_exif_dates() {
        assert_eq!(parse_exif_date(b"2024:07:14 15:04:05"), Some(1_720_969_445));
        assert_eq!(parse_exif_date(b"not a date"), None);
        assert_eq!(parse_exif_date(b"2024:13:14 15:04:05"), None);
    }

    #[test]
    fn converts_gps_dms() {
        let value = Value::Rational(vec![
            exif::Rational { num: 12, denom: 1 },
            exif::Rational { num: 30, denom: 1 },
            exif::Rational { num: 0, denom: 1 },
        ]);
        assert_eq!(dms_to_degrees(&value), Some(12.5));
    }

    #[test]
    fn reads_app1_from_a_synthetic_jpeg() {
        let mut tiff = Vec::new();
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let mut payload = b"Exif\0\0".to_vec();
        payload.extend_from_slice(&tiff);
        let segment_length = (payload.len() + 2) as u16;
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&segment_length.to_be_bytes());
        jpeg.extend_from_slice(&payload);
        // Byte stuffing then a marker that must never be read as EXIF.
        jpeg.extend_from_slice(&[0xFF, 0x00, 0xFF, 0xD9]);

        let path = std::env::temp_dir().join(format!(
            "image-viewer-metadata-test-{}.jpg",
            std::process::id()
        ));
        std::fs::write(&path, &jpeg).expect("write test jpeg");
        assert_eq!(jpeg_exif_payload(&path), Some(tiff.clone()));
        let details = read(&path, 0);
        let _ = std::fs::remove_file(&path);
        // This TIFF has orientation but no date, so the file-date fallback wins.
        assert_eq!(details.date_source, "modified");
    }
}
