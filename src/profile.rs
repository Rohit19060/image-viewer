//! Opt-in timing output for performance work.
//!
//! Set `IMAGE_VIEWER_PROFILE=1` before launching the app to print one line per
//! scan, decode batch, preview and duplicate scan to stderr. With the variable
//! unset the only cost is a cached boolean check.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

/// Whether profiling output is enabled for this process.
pub fn enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("IMAGE_VIEWER_PROFILE")
            .map(|value| !value.is_empty() && value != "0")
            .unwrap_or(false)
    })
}

/// Print one timing line. The message is only formatted when profiling is on.
pub fn report(label: &str, elapsed: Duration, detail: impl std::fmt::Display) {
    if enabled() {
        eprintln!(
            "[image-viewer] {label}: {:.1} ms | {detail}",
            elapsed.as_secs_f64() * 1000.0
        );
    }
}

/// Convenience wrapper for the common "work started at `start`" case.
pub fn report_since(label: &str, start: Instant, detail: impl std::fmt::Display) {
    report(label, start.elapsed(), detail);
}
