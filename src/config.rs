//! Runtime knobs for the workloads that touch many files.
//!
//! The bundled defaults assume a spinning disk: too many simultaneous readers
//! turn a large library into random I/O and make everything slower. Set
//! `IMAGE_VIEWER_IO_THREADS` to a higher number when the library is on an SSD.

/// Number of simultaneous file readers for thumbnails and duplicate scans.
pub fn io_threads(default: usize) -> usize {
    std::env::var("IMAGE_VIEWER_IO_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|&count| count > 0 && count <= 32)
        .unwrap_or(default)
}
