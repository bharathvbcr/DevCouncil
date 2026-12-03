//! Env-gated event timeline diagnostics (`DEVMAP_DIAG_EVENTS`).
//!
//! Disabled unless `DEVMAP_DIAG_EVENTS` names an output file path; when enabled,
//! each call appends a JSON line stamped with monotonic milliseconds so OS
//! filesystem-event delivery latency can be separated from watcher filtering,
//! debounce flushing, and daemon drain latency.

use std::io::Write;
use std::sync::OnceLock;
use std::time::Instant;

static EPOCH: OnceLock<Instant> = OnceLock::new();
static SINK: OnceLock<Option<std::sync::Mutex<std::fs::File>>> = OnceLock::new();

/// Append one timestamped diagnostic event when `DEVMAP_DIAG_EVENTS` is set.
pub fn event(kind: &str, detail: &str) {
    let sink = SINK.get_or_init(|| {
        let path = std::env::var_os("DEVMAP_DIAG_EVENTS")?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok()
            .map(std::sync::Mutex::new)
    });
    let Some(sink) = sink else { return };
    let epoch = EPOCH.get_or_init(Instant::now);
    let ms = epoch.elapsed().as_secs_f64() * 1000.0;
    let line = format!(
        "{{\"pid\":{},\"ms\":{ms:.2},\"kind\":{kind:?},\"detail\":{detail:?}}}\n",
        std::process::id()
    );
    if let Ok(mut file) = sink.lock() {
        let _ = file.write_all(line.as_bytes());
    }
}

/// Whether `DEVMAP_DIAG_EVENTS` instrumentation is enabled.
pub fn enabled() -> bool {
    std::env::var_os("DEVMAP_DIAG_EVENTS").is_some()
}
