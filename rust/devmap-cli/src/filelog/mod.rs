//! A durable, 7-day log for the modes that run where nobody sees stderr: the
//! MCP server, the serve daemon, and the host hook.
//!
//! The file is an *additional* `tracing` layer. Stderr output and the
//! JSON-RPC stdout stay exactly as they were. The invariant the stderr sink
//! already keeps, that no worker or server request can block on a log write,
//! holds here by construction: an event is formatted on the calling thread and
//! handed to one writer thread through a bounded channel with `try_send`. A
//! full channel drops the line and counts it; the writer reports the count as
//! one line when it next writes.
//!
//! Redaction runs on the writer thread, over the finished line, so the cost of
//! scanning for credentials never sits on a request path.
//!
//! Layout, rotation and retention live in [`store`]; time arithmetic in
//! [`clock`]. This module is only in `devmap-cli`: no `devmap-*` library crate
//! carries it, so nothing that vendors those crates changes.

mod clock;
pub(crate) mod store;
#[cfg(test)]
mod tests;

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::{EnvFilter, Layer};

pub(crate) use clock::{iso_seconds, Clock};
pub(crate) use store::{Platform, Policy};

/// Lines queued for the writer before new ones are dropped.
const QUEUE_LINES: usize = 1024;
/// The most one event may weigh once formatted, before redaction.
const RAW_LINE_BYTES: usize = 64 * 1024;
/// The most one line may weigh on disk, after redaction.
const MAX_LINE_BYTES: usize = 8 * 1024;
/// Bytes of queued lines written in one `write`.
const BATCH_BYTES: usize = 64 * 1024;
/// How long [`finish`] waits for the writer to drain.
const FINISH_WAIT: Duration = Duration::from_secs(2);

/// What kind of process this is, which decides its file and whether it prunes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// `mcp` and `serve`: one start marker at once, prune at startup.
    Serving,
    /// `hook`: frequent and short. Opens the file only when it has a line to
    /// write, and never prunes.
    Hook,
}

impl Role {
    pub(crate) fn stem(self) -> &'static str {
        match self {
            Role::Serving => store::STEM_SERVING,
            Role::Hook => store::STEM_HOOK,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub(crate) dir: PathBuf,
    pub(crate) role: Role,
    pub(crate) policy: Policy,
    pub(crate) clock: Clock,
    /// Queue depth; a test shrinks it to force drops.
    pub(crate) queue_lines: usize,
}

impl Settings {
    pub(crate) fn new(dir: PathBuf, role: Role) -> Settings {
        Settings {
            dir,
            role,
            policy: Policy::DEFAULT,
            clock: clock::system_now,
            queue_lines: QUEUE_LINES,
        }
    }
}

enum Message {
    Line(String),
    Finish {
        end_marker: String,
        done: SyncSender<()>,
    },
}

/// The handle `main` keeps: lets [`finish`] reach the writer after the
/// subscriber has been installed and moved.
pub(crate) struct Handle {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicU64>,
    subcommand: &'static str,
    clock: Clock,
}

static ACTIVE: OnceLock<Mutex<Option<Handle>>> = OnceLock::new();

/// Start the writer thread. The layer goes into the subscriber; the handle
/// stays with the caller for [`Handle::finish`].
pub(crate) fn start_local(
    settings: Settings,
    subcommand: &'static str,
) -> io::Result<(FileLayer, Handle)> {
    let (sender, receiver) = mpsc::sync_channel(settings.queue_lines.max(1));
    let dropped = Arc::new(AtomicU64::new(0));
    let header = start_marker(subcommand, (settings.clock)());
    let writer = Writer::new(settings.clone(), header, Arc::clone(&dropped));
    std::thread::Builder::new()
        .name("devmap-filelog".into())
        .spawn(move || writer.run(receiver))?;
    let layer = FileLayer {
        sender: sender.clone(),
        dropped: Arc::clone(&dropped),
        clock: settings.clock,
    };
    let handle = Handle {
        sender,
        dropped,
        subcommand,
        clock: settings.clock,
    };
    Ok((layer, handle))
}

/// [`start_local`], with the handle registered as the process's file log so
/// [`finish`] and [`event`] can reach it.
pub(crate) fn start(settings: Settings, subcommand: &'static str) -> io::Result<FileLayer> {
    let (layer, handle) = start_local(settings, subcommand)?;
    let slot = ACTIVE.get_or_init(|| Mutex::new(None));
    if let Ok(mut slot) = slot.lock() {
        *slot = Some(handle);
    }
    Ok(layer)
}

impl Handle {
    /// Write the end marker and let the writer drain, waiting a bounded time.
    pub(crate) fn finish(self, status: i32) {
        let end_marker = end_marker(self.subcommand, (self.clock)(), status);
        let (done, wait) = mpsc::sync_channel(1);
        let mut message = Message::Finish { end_marker, done };
        let deadline = std::time::Instant::now() + FINISH_WAIT;
        loop {
            match self.sender.try_send(message) {
                Ok(()) => break,
                Err(TrySendError::Full(back)) if std::time::Instant::now() < deadline => {
                    message = back;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
        let _ = wait.recv_timeout(FINISH_WAIT);
    }
}

/// Finish the process's file log. Idempotent, and a no-op when none is
/// active. Call it before any `std::process::exit`, which runs no destructors
/// and would lose what is queued.
pub(crate) fn finish(status: i32) {
    let Some(slot) = ACTIVE.get() else { return };
    if let Some(handle) = slot.lock().ok().and_then(|mut slot| slot.take()) {
        handle.finish(status);
    }
}

/// Record a line that did not come through `tracing` (the error `main` is
/// about to exit with). A no-op when no file log is active.
pub(crate) fn event(level: Level, target: &str, message: &str) {
    let Some(slot) = ACTIVE.get() else { return };
    let Ok(slot) = slot.lock() else { return };
    let Some(handle) = slot.as_ref() else { return };
    let line = format_line((handle.clock)(), level, target, message, &[]);
    send(&handle.sender, &handle.dropped, line);
}

fn send(sender: &SyncSender<Message>, dropped: &AtomicU64, line: String) {
    if sender.try_send(Message::Line(line)).is_err() {
        dropped.fetch_add(1, Ordering::Relaxed);
    }
}

fn os() -> String {
    format!("{} {}", std::env::consts::OS, std::env::consts::ARCH)
}

fn start_marker(subcommand: &str, now: SystemTime) -> String {
    format!(
        "--- devmap {subcommand} start pid {} at {} (v{}, {}) ---",
        std::process::id(),
        clock::iso_seconds(now),
        env!("CARGO_PKG_VERSION"),
        os()
    )
}

fn end_marker(subcommand: &str, now: SystemTime, status: i32) -> String {
    format!(
        "--- devmap {subcommand} end pid {} at {} (exit {status}) ---",
        std::process::id(),
        clock::iso_seconds(now),
    )
}

/// The file's level filter: `DEVMAP_LOG` when it parses (any `EnvFilter`
/// directive, so `debug` or `devmap_serve=trace`), else DEBUG under
/// `--verbose`, else INFO. The stderr layer keeps its own filter.
pub(crate) fn file_filter(
    env: &dyn Fn(&str) -> Option<OsString>,
    verbose: bool,
) -> (EnvFilter, Option<String>) {
    let default = if verbose { "debug" } else { "info" };
    match env("DEVMAP_LOG").and_then(|value| value.into_string().ok()) {
        Some(spec) if !spec.trim().is_empty() => match EnvFilter::try_new(spec.trim()) {
            Ok(filter) => (filter, None),
            Err(error) => (
                EnvFilter::new(default),
                Some(format!("DEVMAP_LOG={spec:?} ignored: {error}")),
            ),
        },
        _ => (EnvFilter::new(default), None),
    }
}

pub(crate) fn real_env(key: &str) -> Option<OsString> {
    std::env::var_os(key)
}

/// The layer for this process, or  when file logging is off or cannot
/// be set up. Never an error: a log that cannot be opened must not stop the
/// server it would have described. A serving process says why on stderr once;
/// a hook stays silent, since its stderr belongs to the host.
pub(crate) fn install(
    role: Role,
    subcommand: &'static str,
    verbose: bool,
    env: &dyn Fn(&str) -> Option<OsString>,
) -> Option<Box<dyn Layer<tracing_subscriber::Registry> + Send + Sync>> {
    if !store::enabled(env) {
        return None;
    }
    let quiet = role == Role::Hook;
    let dir = match store::resolve_dir(env, Platform::current()) {
        Ok(dir) => dir,
        Err(why) => {
            if !quiet {
                crate::diagnostic(format_args!("DevMap file log is off: {why}"));
            }
            return None;
        }
    };
    let (filter, ignored) = file_filter(env, verbose);
    if let (Some(note), false) = (ignored, quiet) {
        crate::diagnostic(format_args!("DevMap: {note}"));
    }
    match start(Settings::new(dir, role), subcommand) {
        Ok(layer) => Some(layer.with_filter(filter).boxed()),
        Err(error) => {
            if !quiet {
                crate::diagnostic(format_args!("DevMap file log is off: {error}"));
            }
            None
        }
    }
}

/// `<ISO-8601 UTC> <LEVEL> [<target>] <message> <fields>`, one line, no ANSI.
/// Control characters in the message or a field are written escaped, so an
/// event cannot start a second line or forge a marker.
pub(crate) fn format_line(
    now: SystemTime,
    level: Level,
    target: &str,
    message: &str,
    fields: &[(String, String)],
) -> String {
    let mut line = String::with_capacity(64 + message.len());
    let _ = write!(line, "{} {level} [{target}] ", clock::iso_millis(now));
    push_escaped(&mut line, message);
    for (name, value) in fields {
        line.push(' ');
        push_escaped(&mut line, name);
        line.push('=');
        push_escaped(&mut line, value);
    }
    cap_raw(&mut line);
    line
}

fn push_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            ch if ch.is_control() => {
                let _ = write!(out, "\\u{{{:x}}}", ch as u32);
            }
            ch => out.push(ch),
        }
    }
}

/// Cut `line` to [`RAW_LINE_BYTES`], backing up to a space so a credential is
/// not cut in the middle (a torn token would escape the redactor's shapes).
fn cap_raw(line: &mut String) {
    if line.len() <= RAW_LINE_BYTES {
        return;
    }
    let mut cut = RAW_LINE_BYTES;
    while !line.is_char_boundary(cut) {
        cut -= 1;
    }
    if let Some(space) = line[..cut].rfind(' ') {
        if cut - space < 512 {
            cut = space;
        }
    }
    let lost = line.len() - cut;
    line.truncate(cut);
    let _ = write!(line, " …[{lost} bytes cut]");
}

/// Redact credentials, then bound the line. In that order: cutting first
/// could leave the front of a token that no shape recognises.
fn finish_line(line: &str) -> String {
    let mut redacted = dc_redact::redact_secrets(line);
    if redacted.len() > MAX_LINE_BYTES {
        let mut cut = MAX_LINE_BYTES;
        while !redacted.is_char_boundary(cut) {
            cut -= 1;
        }
        let lost = redacted.len() - cut;
        redacted.truncate(cut);
        let _ = write!(redacted, " …[{lost} bytes cut]");
    }
    redacted
}

struct Fields {
    message: String,
    fields: Vec<(String, String)>,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else {
            self.fields
                .push((field.name().to_string(), format!("{value:?}")));
        }
    }
}

/// The `tracing` layer: formats an event and hands it to the writer.
pub(crate) struct FileLayer {
    sender: SyncSender<Message>,
    dropped: Arc<AtomicU64>,
    clock: Clock,
}

impl<S: Subscriber> Layer<S> for FileLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut visitor = Fields {
            message: String::new(),
            fields: Vec::new(),
        };
        event.record(&mut visitor);
        let metadata = event.metadata();
        let line = format_line(
            (self.clock)(),
            *metadata.level(),
            metadata.target(),
            &visitor.message,
            &visitor.fields,
        );
        send(&self.sender, &self.dropped, line);
    }
}

/// The single writer thread. Owns the file handle, rotation and pruning.
struct Writer {
    settings: Settings,
    /// Written before the first line (hook) or at once (serving).
    header: Option<String>,
    dropped: Arc<AtomicU64>,
    file: Option<std::fs::File>,
    wrote_anything: bool,
    reported_failure: bool,
}

impl Writer {
    fn new(settings: Settings, header: String, dropped: Arc<AtomicU64>) -> Writer {
        Writer {
            settings,
            header: Some(header),
            dropped,
            file: None,
            wrote_anything: false,
            reported_failure: false,
        }
    }

    fn run(mut self, receiver: Receiver<Message>) {
        if self.settings.role == Role::Serving {
            let header = self.header.take();
            self.write_batch(header.into_iter().collect());
            // Off the request path: this thread only writes the log.
            let _ = store::prune(
                &self.settings.dir,
                (self.settings.clock)(),
                &self.settings.policy,
            );
        }
        while let Ok(first) = receiver.recv() {
            let mut lines = Vec::new();
            let mut bytes = 0;
            let mut finish = None;
            let mut next = Some(first);
            while let Some(message) = next.take() {
                match message {
                    Message::Line(line) => {
                        bytes += line.len();
                        lines.push(finish_line(&line));
                    }
                    Message::Finish { end_marker, done } => {
                        finish = Some((end_marker, done));
                        break;
                    }
                }
                if bytes < BATCH_BYTES {
                    next = receiver.try_recv().ok();
                }
            }
            self.write_batch(lines);
            if let Some((end_marker, done)) = finish {
                if self.wrote_anything {
                    self.write_batch(vec![end_marker]);
                }
                let _ = done.send(());
                return;
            }
        }
    }

    /// Append `lines` (and, first, the drop summary and a pending header).
    fn write_batch(&mut self, mut lines: Vec<String>) {
        let dropped = self.dropped.swap(0, Ordering::Relaxed);
        if dropped > 0 {
            lines.insert(
                0,
                format_line(
                    (self.settings.clock)(),
                    Level::WARN,
                    "devmap::filelog",
                    &format!("{dropped} log line(s) dropped: the writer queue was full"),
                    &[],
                ),
            );
        }
        if lines.is_empty() {
            return;
        }
        if let Some(header) = self.header.take() {
            lines.insert(0, header);
        }
        let mut buffer = String::with_capacity(lines.iter().map(|l| l.len() + 1).sum());
        for line in &lines {
            buffer.push_str(line);
            buffer.push('\n');
        }
        match self.append(buffer.as_bytes()) {
            Ok(()) => self.wrote_anything = true,
            Err(error) => {
                // One diagnostic per process; the lines are lost, and say so
                // nowhere else because there is nowhere else.
                if !self.reported_failure {
                    self.reported_failure = true;
                    crate::diagnostic(format_args!(
                        "DevMap file log unavailable in {}: {error}",
                        self.settings.dir.display()
                    ));
                }
            }
        }
    }

    fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        let dir = &self.settings.dir;
        let stem = self.settings.role.stem();
        let live = store::live_path(dir, stem);
        let now = (self.settings.clock)();
        // Another process may have rotated since the last batch: the handle
        // then points at an archive. Check before every write; it is one stat.
        if self
            .file
            .as_ref()
            .is_some_and(|file| store::is_stale(file, &live))
        {
            self.file = None;
        }
        if self.file.is_none() {
            store::ensure_dir(dir)?;
        }
        if store::rotation_due_for(&live, now, &self.settings.policy) {
            // A rotation that failed is not a reason to lose the line.
            let _ = store::rotate_if_due(dir, stem, now, &self.settings.policy);
            self.file = None;
        }
        if self.file.is_none() {
            self.file = Some(store::open_append(&live)?);
        }
        let file = self.file.as_mut().expect("opened above");
        match file.write_all(bytes).and_then(|()| file.flush()) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.file = None;
                Err(error)
            }
        }
    }
}
