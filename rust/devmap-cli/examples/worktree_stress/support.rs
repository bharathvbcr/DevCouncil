//! Editor-retry and IPC-probe admission for the native capacity harness.
//!
//! These are the two pieces the capacity harness has to unit-test in isolation:
//! Windows sharing-violation retries must not drop an edit, and probe
//! processes must stay bounded independently of editor concurrency.

use std::io;
use std::path::Path;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

/// Model bounded editor retries for Windows rename/delete sharing races.
///
/// Access-denied can also be permanent. Exhaustion propagates the actual error;
/// no edit or graph assertion is skipped. Other OS/errors are never retried.
pub fn retry_file_operation<T>(
    mut operation: impl FnMut() -> io::Result<T>,
    windows: bool,
    deadline_seconds: f64,
    mut on_retry: impl FnMut(),
) -> io::Result<T> {
    if !(0.0..=5.0).contains(&deadline_seconds) || !deadline_seconds.is_finite() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "filesystem retry budget must be 0..5 seconds",
        ));
    }
    let deadline_at = Instant::now() + Duration::from_secs_f64(deadline_seconds);
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error) => {
                let remaining = deadline_at.saturating_duration_since(Instant::now());
                if !windows || !is_windows_sharing_violation(&error) || remaining.is_zero() {
                    return Err(error);
                }
                on_retry();
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
        }
    }
}

fn is_windows_sharing_violation(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(5 | 32 | 33))
}

/// How long the probes may go without one answer before the run fails.
pub const PROBE_STALL_SECONDS: f64 = 30.0;

/// The most the median IPC exchange of one round may take.
///
/// In the slowest rounds seen on a hosted runner (Windows, 128 daemons on 4
/// cores) a whole probe averaged 1.9 to 2.4 s, its process start included, so
/// the median exchange was under 4.8 s even if the daemon took all of it.
pub const MEDIAN_EXCHANGE_LIMIT_MS: f64 = 5000.0;

/// Bound measurement processes independently of editor/daemon concurrency.
///
/// 256 editors ask at once for a few slots, so how long one waits is the length
/// of that queue. A fixed limit on the wait therefore failed runs in which
/// every daemon was answering. A waiter gives up when no probe at all has been
/// answered for `stall`: that is what daemons that stopped answering look like,
/// however long the queue. How long an answer took is judged from the exchange
/// itself, by [`too_slow`].
pub struct ProbeAdmission {
    max: usize,
    stall: Duration,
    state: Mutex<AdmissionState>,
    cond: Condvar,
}

struct AdmissionState {
    active: usize,
    peak: usize,
    last_answer: Option<Instant>,
}

impl ProbeAdmission {
    pub fn new(workers: usize, stall_seconds: f64) -> Result<Self, &'static str> {
        if !(1..=32).contains(&workers) {
            return Err("probe workers must be 1..32");
        }
        if !(0.0..=30.0).contains(&stall_seconds) || !stall_seconds.is_finite() {
            return Err("probe stall limit must be 0..30 seconds");
        }
        Ok(Self {
            max: workers,
            stall: Duration::from_secs_f64(stall_seconds),
            state: Mutex::new(AdmissionState {
                active: 0,
                peak: 0,
                last_answer: None,
            }),
            cond: Condvar::new(),
        })
    }

    pub fn peak(&self) -> usize {
        self.state.lock().expect("admission lock").peak
    }

    /// Run `operation` in a slot, passing it how long it waited for one. `Ok`
    /// counts as an answer; an error does not, or a fleet that hangs would keep
    /// its queue alive with timeouts.
    pub fn run<T, E: From<ProbesStalled>, F: FnOnce(Duration) -> Result<T, E>>(
        &self,
        operation: F,
    ) -> Result<T, E> {
        let mut guard = self.state.lock().expect("admission lock");
        let asked = Instant::now();
        while guard.active >= self.max {
            let quiet_since = guard.last_answer.map_or(asked, |at| at.max(asked));
            let remaining = self.stall.saturating_sub(quiet_since.elapsed());
            if remaining.is_zero() {
                return Err(ProbesStalled.into());
            }
            guard = self
                .cond
                .wait_timeout(guard, remaining)
                .expect("admission wait")
                .0;
        }
        guard.active += 1;
        guard.peak = guard.peak.max(guard.active);
        drop(guard);
        let result = operation(asked.elapsed());
        let mut guard = self.state.lock().expect("admission lock");
        guard.active -= 1;
        if result.is_ok() {
            guard.last_answer = Some(Instant::now());
        }
        self.cond.notify_one();
        result
    }
}

/// Why one round's IPC exchanges are too slow, or `None` when they are not.
pub fn too_slow(exchange_ms: &[f64]) -> Option<String> {
    let mut sorted = exchange_ms.to_vec();
    sorted.sort_by(f64::total_cmp);
    let median = *sorted.get(sorted.len() / 2)?;
    (median > MEDIAN_EXCHANGE_LIMIT_MS).then(|| {
        format!(
            "daemons answer slowly: the median of {} IPC exchanges took {median:.0} ms, over the \
             limit of {MEDIAN_EXCHANGE_LIMIT_MS:.0} ms",
            sorted.len()
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbesStalled;

impl std::fmt::Display for ProbesStalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "no IPC probe was answered while this one waited for a slot; the daemons stalled",
        )
    }
}

impl std::error::Error for ProbesStalled {}

impl From<ProbesStalled> for io::Error {
    fn from(value: ProbesStalled) -> Self {
        io::Error::new(io::ErrorKind::TimedOut, value)
    }
}

/// The sample count, median, 95th percentile and maximum of `ms`, rounded to
/// microseconds, or `None` for no samples.
pub fn latency_summary(mut ms: Vec<f64>) -> Option<serde_json::Value> {
    ms.sort_by(f64::total_cmp);
    let rounded = |value: f64| (value * 1000.0).round() / 1000.0;
    let max = *ms.last()?;
    let p95 = ((ms.len() as f64) * 0.95) as usize;
    Some(serde_json::json!({
        "samples": ms.len(),
        "p50": rounded(ms[ms.len() / 2]),
        "p95": rounded(ms[p95.min(ms.len() - 1)]),
        "max": rounded(max),
    }))
}

/// Windows has no AF_UNIX fallback; the native `ipc_probe` is mandatory there.
pub fn require_ipc_probe(windows: bool, probe: Option<&Path>) -> io::Result<()> {
    if windows && probe.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Windows requires --ipc-probe (cargo build -p devmap-cli --example ipc_probe)",
        ));
    }
    Ok(())
}

/// An empty snapshot cannot prove incremental == cold; both sides must have rows.
pub fn graph_proves_equivalence(node_count: usize, edge_count: usize) -> bool {
    node_count > 0 && edge_count > 0
}

/// Startup poll, matching the Python harness: a dead child is never "ready",
/// even if a leftover endpoint still exists for the successor to reclaim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupDecision {
    Ready,
    Retry,
    Exited,
}

pub fn classify_startup(
    child_exited: bool,
    can_attempt_ipc: bool,
    ipc_ok: Option<bool>,
) -> StartupDecision {
    if child_exited {
        return StartupDecision::Exited;
    }
    if !can_attempt_ipc {
        return StartupDecision::Retry;
    }
    if ipc_ok == Some(true) {
        return StartupDecision::Ready;
    }
    StartupDecision::Retry
}

/// Bytes of a dead daemon's own log carried into the harness error.
pub const DAEMON_EXIT_LOG_TAIL_BYTES: usize = 2048;

/// The error for a daemon that exited while the harness waited on it. It names
/// how the process ended (an error exit and a kill by signal are different
/// failures) and ends with that daemon's own log. Without that log, a receipt
/// that showed other daemons' logs could not say why this one died.
pub fn daemon_exit_report(i: usize, phase: &str, status: &str, log: &[u8]) -> String {
    let start = log.len().saturating_sub(DAEMON_EXIT_LOG_TAIL_BYTES);
    let mut tail = &log[start..];
    if start > 0 {
        // Start on a whole line, unless one line is longer than the window.
        if let Some(newline) = tail.iter().position(|&b| b == b'\n') {
            tail = &tail[newline + 1..];
        }
    }
    let text = String::from_utf8_lossy(tail);
    let text = text.trim();
    if text.is_empty() {
        format!("daemon {i} exited during {phase} ({status}); its log is empty")
    } else {
        format!("daemon {i} exited during {phase} ({status}); its log ends:\n{text}")
    }
}

/// A failed run cannot keep `passed: true`. Cleanup failure is the same class.
pub fn finalize_pass_flag(passed: bool, has_error: bool, cleanup_failed: bool) -> bool {
    passed && !has_error && !cleanup_failed
}

/// Simultaneous editor start; times out instead of deadlocking if a party never arrives.
pub struct StartBarrier {
    parties: usize,
    timeout: Duration,
    state: Mutex<StartState>,
    cond: Condvar,
}

struct StartState {
    arrived: usize,
    generation: u64,
    broken: bool,
}

impl StartBarrier {
    pub fn new(parties: usize, timeout_seconds: f64) -> io::Result<Self> {
        if parties == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "start barrier needs at least one party",
            ));
        }
        if !(0.0..=60.0).contains(&timeout_seconds) || !timeout_seconds.is_finite() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "start barrier timeout must be 0..60 seconds",
            ));
        }
        Ok(Self {
            parties,
            timeout: Duration::from_secs_f64(timeout_seconds),
            state: Mutex::new(StartState {
                arrived: 0,
                generation: 0,
                broken: false,
            }),
            cond: Condvar::new(),
        })
    }

    pub fn wait(&self) -> io::Result<()> {
        let mut guard = self.state.lock().expect("start barrier");
        if guard.broken {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "start barrier broken",
            ));
        }
        let gen = guard.generation;
        guard.arrived += 1;
        if guard.arrived == self.parties {
            guard.arrived = 0;
            guard.generation += 1;
            self.cond.notify_all();
            return Ok(());
        }
        let deadline = Instant::now() + self.timeout;
        while guard.generation == gen && !guard.broken {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                guard.broken = true;
                self.cond.notify_all();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "start barrier timed out",
                ));
            }
            let (next, timed_out) = self
                .cond
                .wait_timeout(guard, remaining)
                .expect("start barrier wait");
            guard = next;
            if timed_out.timed_out() && guard.generation == gen && !guard.broken {
                guard.broken = true;
                self.cond.notify_all();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "start barrier timed out",
                ));
            }
        }
        if guard.broken && guard.generation == gen {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "start barrier broken",
            ));
        }
        Ok(())
    }
}

/// What the index holds for the files the editors touch, newest first: each
/// row's generations, content hash and names. It tells a drain that kept a
/// file's old state from one that took the file for deleted.
pub fn index_history(conn: &rusqlite::Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT p.path, r.valid_from, r.valid_to, f.content_hash, \
                (SELECT group_concat(n.name) FROM payload_nodes n \
                  WHERE n.payload_id = r.payload_id) \
         FROM file_rows r \
         JOIN paths p ON p.id = r.file_id \
         JOIN file_payloads f ON f.payload_id = r.payload_id \
         WHERE p.path GLOB 'agent*' OR p.path GLOB 'renamed*' OR p.path GLOB 'deleted*' \
         ORDER BY r.valid_from DESC, p.path LIMIT 24",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(format!(
            "{} from={} to={:?} hash={} names={:?}",
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?
        ))
    })?;
    rows.collect()
}
