//! Diagnostic trace for the stuck-loading investigation (item A): every
//! background job logs one line per event (what triggered it, game, id,
//! start, end, result, duration). Enabled only with `SVAROG_TRACE=1`;
//! otherwise a no-op, so normal runs pay nothing. Events are rare (a few per
//! minute at most), so opening the file per line is cheap and keeps the
//! trace thread-safe without locks.

use std::fs::OpenOptions;
use std::io::Write;
use std::time::Instant;

/// Append one trace line with a unix timestamp. Never panics.
pub fn log(event: &str) {
    if std::env::var_os("SVAROG_TRACE").is_none() {
        return;
    }
    let Some(dir) = crate::cache::app_data_dir() else {
        return;
    };
    let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("trace.log"))
    else {
        return;
    };
    let _ = writeln!(
        file,
        "{} {event}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    );
}

/// `let t = trace::timer();` then `trace::log(&format!("... dur={}ms", t.elapsed_ms()));`
pub struct Timer(Instant);

impl Timer {
    pub fn elapsed_ms(&self) -> u128 {
        self.0.elapsed().as_millis()
    }
}

pub fn timer() -> Timer {
    Timer(Instant::now())
}