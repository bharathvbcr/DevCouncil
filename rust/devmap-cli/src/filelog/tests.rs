//! The durable log's own rules, driven with explicit instants and scratch
//! directories. The end-to-end behaviour through the real binary is
//! `tests/a_background_mode_writes_a_durable_log.rs`.

use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tracing::Level;
use tracing_subscriber::layer::SubscriberExt;

use super::clock::{self, at};
use super::store::{self, Kind, Platform, Policy};
use super::*;

const DAY: u64 = 86_400;
/// 2026-11-28T10:00:00Z.
const NOW: u64 = 1_795_860_000;

fn scratch(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-filelog-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn touch(dir: &Path, name: &str, bytes: usize, mtime: SystemTime) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, vec![b'x'; bytes]).unwrap();
    OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(mtime)
        .unwrap();
    path
}

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
    let pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |key| {
        pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| OsString::from(v))
    }
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Poll until `done`, up to five seconds: the writer is another thread.
fn eventually(mut done: impl FnMut() -> bool) -> bool {
    for _ in 0..500 {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

// --- time ---------------------------------------------------------------

#[test]
fn instants_format_as_utc_iso_and_archive_stamps() {
    assert_eq!(clock::iso_millis(at(0)), "1970-01-01T00:00:00.000Z");
    assert_eq!(clock::iso_millis(at(NOW)), "2026-11-28T10:00:00.000Z");
    assert_eq!(
        clock::iso_seconds(at(1_709_251_199)),
        "2024-02-29T23:59:59Z"
    );
    assert_eq!(clock::archive_stamp(at(NOW)), "2026-11-28T100000Z");
    assert!(clock::is_archive_stamp("2026-11-28T100000Z"));
    assert!(!clock::is_archive_stamp("2026-11-28T10:00:00Z"));
    assert!(!clock::is_archive_stamp("2026-11-28T100000"));
    assert_ne!(clock::utc_day(at(NOW)), clock::utc_day(at(NOW - 11 * 3600)));
}

// --- location and switches ---------------------------------------------

/// An absolute path on the host running the test. `resolve_dir` judges
/// absoluteness with the host's `Path`, which is right in production (the
/// platform asked about is the one running), so a fixture spelled `/Users/a`
/// is not absolute on Windows and must not be used to test the other rows.
fn host_abs(rel: &str) -> String {
    let root = if cfg!(windows) { r"C:\" } else { "/" };
    Path::new(root).join(rel).to_string_lossy().into_owned()
}

#[test]
fn the_directory_is_per_user_per_platform_and_overridable() {
    let (home_dir, lad, state, elsewhere) = (
        host_abs("Users/a"),
        host_abs("lad"),
        host_abs("state"),
        host_abs("elsewhere"),
    );
    let home = env_of(&[("HOME", &home_dir), ("LOCALAPPDATA", &lad)]);
    assert_eq!(
        store::resolve_dir(&home, Platform::Mac).unwrap(),
        Path::new(&home_dir)
            .join("Library")
            .join("Logs")
            .join("DevCouncil")
    );
    assert_eq!(
        store::resolve_dir(&home, Platform::Other).unwrap(),
        Path::new(&home_dir)
            .join(".local")
            .join("state")
            .join("devcouncil")
            .join("logs")
    );
    assert_eq!(
        store::resolve_dir(&home, Platform::Windows).unwrap(),
        Path::new(&lad).join("DevCouncil").join("logs")
    );
    let xdg = env_of(&[("HOME", &home_dir), ("XDG_STATE_HOME", &state)]);
    assert_eq!(
        store::resolve_dir(&xdg, Platform::Other).unwrap(),
        Path::new(&state).join("devcouncil").join("logs")
    );
    let over = env_of(&[("HOME", &home_dir), ("DEVMAP_LOG_DIR", &elsewhere)]);
    assert_eq!(
        store::resolve_dir(&over, Platform::Mac).unwrap(),
        Path::new(&elsewhere)
    );
}

#[test]
fn a_directory_that_could_land_in_a_repository_is_refused() {
    let relative = env_of(&[("HOME", "/Users/a"), ("DEVMAP_LOG_DIR", "logs")]);
    assert!(store::resolve_dir(&relative, Platform::Mac).is_err());
    let no_home = env_of(&[]);
    assert!(store::resolve_dir(&no_home, Platform::Mac).is_err());
    let relative_home = env_of(&[("HOME", "home")]);
    assert!(store::resolve_dir(&relative_home, Platform::Other).is_err());
}

#[test]
fn only_an_explicit_falsy_value_turns_the_file_log_off() {
    assert!(store::enabled(&env_of(&[])));
    assert!(store::enabled(&env_of(&[("DEVMAP_FILE_LOG", "1")])));
    assert!(store::enabled(&env_of(&[("DEVMAP_FILE_LOG", "yes")])));
    for off in ["0", "false", "OFF", " no "] {
        assert!(
            !store::enabled(&env_of(&[("DEVMAP_FILE_LOG", off)])),
            "{off}"
        );
    }
}

#[test]
fn the_file_level_is_info_debug_under_verbose_or_whatever_devmap_log_says() {
    let none = env_of(&[]);
    assert_eq!(file_filter(&none, false).0.to_string(), "info");
    assert_eq!(file_filter(&none, true).0.to_string(), "debug");
    let set = env_of(&[("DEVMAP_LOG", "trace")]);
    assert_eq!(file_filter(&set, false).0.to_string(), "trace");
    let bad = env_of(&[("DEVMAP_LOG", "devmap=notalevel")]);
    let (filter, note) = file_filter(&bad, false);
    assert_eq!(filter.to_string(), "info");
    assert!(note.unwrap().contains("DEVMAP_LOG"));
}

// --- names ---------------------------------------------------------------

#[test]
fn only_our_exact_archive_names_are_ours() {
    for ours in [
        "devmap.2026-11-28T100000Z.log",
        "devmap.2026-11-28T100000Z.1.log",
        "devmap-hook.2026-11-28T100000Z.12.log",
    ] {
        assert!(store::archive_stem(ours).is_some(), "{ours}");
    }
    assert_eq!(
        store::archive_stem("devmap-hook.2026-11-28T100000Z.log"),
        Some("devmap-hook")
    );
    for foreign in [
        "devmap.log",
        "devmap-hook.log",
        "devmap.log.lock",
        "devcouncil.2026-11-28T100000Z.log",
        "devcouncil-hook.2026-11-28T100000Z.log",
        "devmapx.2026-11-28T100000Z.log",
        "devmap.2026-11-28T100000Z.log.bak",
        "devmap.2026-11-28T100000Z..log",
        "devmap.2026-11-28T100000Z.x.log",
        "devmap.latest.log",
        "notes.txt",
    ] {
        assert!(store::archive_stem(foreign).is_none(), "{foreign}");
    }
}

// --- rotation ---------------------------------------------------------

#[test]
fn a_live_file_from_an_earlier_utc_day_rotates_under_its_last_write_stamp() {
    let dir = scratch("day");
    let yesterday = at(NOW - DAY);
    touch(&dir, "devmap.log", 10, yesterday);
    let rotated = store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
        .unwrap()
        .expect("rotated");
    assert_eq!(
        rotated.file_name().unwrap().to_str().unwrap(),
        "devmap.2026-11-27T100000Z.log"
    );
    assert!(!dir.join("devmap.log").exists());
    assert_eq!(fs::read(&rotated).unwrap().len(), 10);
}

#[test]
fn a_live_file_written_today_and_under_the_cap_stays() {
    let dir = scratch("keep");
    touch(&dir, "devmap.log", 10, at(NOW - 3600));
    assert!(
        store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
            .unwrap()
            .is_none()
    );
    assert!(dir.join("devmap.log").exists());
    assert!(
        store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_live_file_past_the_size_cap_rotates_even_within_the_day() {
    let dir = scratch("size");
    touch(&dir, "devmap.log", 2 * 1024 * 1024 + 1, at(NOW - 60));
    assert!(
        store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
            .unwrap()
            .is_some()
    );
    touch(&dir, "devmap.log", 2 * 1024 * 1024, at(NOW - 60));
    assert!(
        store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
            .unwrap()
            .is_none(),
        "exactly the cap is not past it"
    );
}

#[test]
fn a_taken_archive_name_gets_a_numeric_suffix() {
    let dir = scratch("collide");
    let stamp = at(NOW - DAY);
    touch(&dir, "devmap.2026-11-27T100000Z.log", 1, stamp);
    touch(&dir, "devmap.log", 5, stamp);
    let rotated = store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
        .unwrap()
        .unwrap();
    assert_eq!(
        rotated.file_name().unwrap().to_str().unwrap(),
        "devmap.2026-11-27T100000Z.1.log"
    );
    assert_eq!(
        fs::read(dir.join("devmap.2026-11-27T100000Z.log"))
            .unwrap()
            .len(),
        1,
        "the earlier archive is not overwritten"
    );
}

#[test]
fn several_rotators_that_all_see_the_file_due_make_one_archive() {
    let dir = scratch("race");
    touch(&dir, "devmap.log", 10, at(NOW - DAY));
    let dir = Arc::new(dir);
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let dir = Arc::clone(&dir);
            std::thread::spawn(move || {
                store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
                    .unwrap()
                    .is_some()
            })
        })
        .collect();
    let rotated = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .filter(|rotated| *rotated)
        .count();
    assert_eq!(rotated, 1);
    let archives = names(&dir)
        .into_iter()
        .filter(|name| store::archive_stem(name).is_some())
        .count();
    assert_eq!(archives, 1);
}

#[test]
fn a_symlink_at_the_live_name_is_neither_rotated_nor_opened() {
    #[cfg(unix)]
    {
        let dir = scratch("livelink");
        let outside = touch(&dir, "target.txt", 3, at(NOW - 30 * DAY));
        std::os::unix::fs::symlink(&outside, dir.join("devmap.log")).unwrap();
        assert!(
            store::rotate_if_due(&dir, "devmap", at(NOW), &Policy::DEFAULT)
                .unwrap()
                .is_none()
        );
        assert!(store::open_append(&dir.join("devmap.log")).is_err());
        assert_eq!(fs::read(&outside).unwrap(), b"xxx");
    }
}

// --- prune -----------------------------------------------------------

#[test]
fn prune_removes_archives_past_seven_days_and_keeps_the_rest() {
    let dir = scratch("age");
    let old = at(NOW - 8 * DAY);
    let young = at(NOW - 6 * DAY);
    touch(&dir, "devmap.2026-11-20T100000Z.log", 4, old);
    touch(&dir, "devmap-hook.2026-11-20T100000Z.log", 4, old);
    touch(&dir, "devmap.2026-11-22T100000Z.log", 4, young);
    // The live file is never pruned, however old.
    touch(&dir, "devmap.log", 4, old);
    let report = store::prune(&dir, at(NOW), &Policy::DEFAULT).unwrap();
    assert_eq!(report.removed, 2);
    assert_eq!(
        names(&dir),
        vec!["devmap.2026-11-22T100000Z.log", "devmap.log"]
    );
}

#[test]
fn prune_touches_nothing_that_is_not_ours() {
    let dir = scratch("foreign");
    let old = at(NOW - 30 * DAY);
    for name in [
        "devcouncil.2026-11-01T100000Z.log",
        "devcouncil.log",
        "devmap.log.lock",
        "notes.txt",
        "devmapx.2026-11-01T100000Z.log",
    ] {
        touch(&dir, name, 4, old);
    }
    fs::create_dir(dir.join("devmap.2026-11-01T100000Z.log")).unwrap();
    let before = names(&dir);
    let report = store::prune(&dir, at(NOW), &Policy::DEFAULT).unwrap();
    assert_eq!(report.removed, 0);
    assert_eq!(names(&dir), before);
}

#[test]
fn prune_never_follows_a_symlink_named_like_an_archive() {
    #[cfg(unix)]
    {
        let dir = scratch("archivelink");
        let outside_dir = scratch("outside");
        let precious = touch(&outside_dir, "precious.txt", 6, at(NOW - 30 * DAY));
        let link = dir.join("devmap.2026-11-01T100000Z.log");
        std::os::unix::fs::symlink(&precious, &link).unwrap();
        let report = store::prune(&dir, at(NOW), &Policy::DEFAULT).unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(fs::read(&precious).unwrap(), b"xxxxxx");
        assert!(
            fs::symlink_metadata(&link).is_ok(),
            "the link is left alone"
        );
    }
}

#[test]
fn prune_holds_the_directory_to_its_cap_oldest_archive_first() {
    let dir = scratch("cap");
    let policy = Policy {
        dir_cap_bytes: 25,
        ..Policy::DEFAULT
    };
    touch(&dir, "devmap.2026-11-24T100000Z.log", 10, at(NOW - 4 * DAY));
    touch(&dir, "devmap.2026-11-25T100000Z.log", 10, at(NOW - 3 * DAY));
    touch(&dir, "devmap.2026-11-26T100000Z.log", 10, at(NOW - 2 * DAY));
    touch(&dir, "devmap.log", 10, at(NOW - 60));
    // 40 bytes against a cap of 25: the two oldest archives go, the newest
    // archive and the live file stay (20 bytes).
    let report = store::prune(&dir, at(NOW), &policy).unwrap();
    assert_eq!(report.removed, 2);
    assert_eq!(
        names(&dir),
        vec!["devmap.2026-11-26T100000Z.log", "devmap.log"]
    );
}

#[test]
fn a_live_file_alone_over_the_cap_is_not_removed() {
    let dir = scratch("capLive");
    let policy = Policy {
        dir_cap_bytes: 5,
        ..Policy::DEFAULT
    };
    touch(&dir, "devmap.log", 50, at(NOW - 60));
    store::prune(&dir, at(NOW), &policy).unwrap();
    assert!(dir.join("devmap.log").exists());
}

// --- opening -----------------------------------------------------------

#[cfg(unix)]
#[test]
fn files_are_private_and_the_open_refuses_what_is_not_a_plain_single_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("open").join("made").join("here");
    store::ensure_dir(&dir).unwrap();
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    let live = dir.join("devmap.log");
    drop(store::open_append(&live).unwrap());
    assert_eq!(
        fs::metadata(&live).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // A second hard link would make appends land in another name too.
    fs::hard_link(&live, dir.join("alias")).unwrap();
    assert!(store::open_append(&live).is_err());
    fs::remove_file(dir.join("alias")).unwrap();
    assert!(store::open_append(&live).is_ok());

    // A directory and a FIFO at the name are refused, not opened or hung on.
    let as_dir = dir.join("asdir.log");
    fs::create_dir(&as_dir).unwrap();
    assert!(store::open_append(&as_dir).is_err());
    let fifo = dir.join("fifo.log");
    let status = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap();
    assert!(status.success());
    assert!(store::open_append(&fifo).is_err());
}

// --- lines -------------------------------------------------------------

#[test]
fn a_line_is_stamp_level_target_message_then_fields_on_one_line() {
    let line = format_line(
        at(NOW),
        Level::WARN,
        "devmap::serve",
        "socket gone",
        &[
            ("path".into(), "\"/tmp/s\"".into()),
            ("retries".into(), "3".into()),
        ],
    );
    assert_eq!(
        line,
        "2026-11-28T10:00:00.000Z WARN [devmap::serve] socket gone path=\"/tmp/s\" retries=3"
    );
    assert!(!line.contains('\u{1b}'));
}

#[test]
fn an_event_cannot_start_a_second_line_or_carry_control_bytes() {
    let line = format_line(
        at(NOW),
        Level::INFO,
        "t",
        "a\n--- devmap mcp end pid 1 at x (exit 0) ---\r\u{1b}[31m",
        &[("k\n".into(), "v\u{7}".into())],
    );
    assert!(!line.contains('\n') && !line.contains('\r'));
    assert!(!line.chars().any(char::is_control));
    assert!(line.contains("\\n--- devmap mcp end"));
}

#[test]
fn an_oversized_event_is_cut_after_redaction_not_before() {
    let token = format!("ghp_{}", "a1B2c3D4e5".repeat(4));
    let message = format!("{} {token}", "x".repeat(MAX_LINE_BYTES - 20));
    let raw = format_line(at(NOW), Level::INFO, "t", &message, &[]);
    let finished = finish_line(&raw);
    assert!(!finished.contains(&token));
    assert!(
        !finished.contains("ghp_a1B2c3D4e5a1B2c3D4e5"),
        "no fragment of the token"
    );
    assert!(finished.len() <= MAX_LINE_BYTES + 40);
    let huge = format_line(at(NOW), Level::INFO, "t", &"é".repeat(RAW_LINE_BYTES), &[]);
    assert!(huge.len() < RAW_LINE_BYTES + 64);
    assert!(finish_line(&huge).len() <= MAX_LINE_BYTES + 40);
}

// --- the writer --------------------------------------------------------

fn settings(dir: &Path, role: Role) -> Settings {
    Settings::new(dir.to_path_buf(), role)
}

fn read(dir: &Path, name: &str) -> String {
    fs::read_to_string(dir.join(name)).unwrap_or_default()
}

#[test]
fn a_serving_log_opens_with_a_start_marker_and_closes_with_an_end_marker() {
    let dir = scratch("session");
    let (layer, handle) = start_local(settings(&dir, Role::Serving), "mcp").unwrap();
    let subscriber = tracing_subscriber::registry().with(tracing_subscriber::Layer::with_filter(
        layer,
        EnvFilter::new("info"),
    ));
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(root = "/r", "index opened");
        tracing::debug!("not at info");
    });
    handle.finish(0);
    let text = read(&dir, "devmap.log");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].starts_with(&format!(
        "--- devmap mcp start pid {} at ",
        std::process::id()
    )));
    assert!(lines[0].contains(&format!("(v{}, ", env!("CARGO_PKG_VERSION"))));
    assert!(lines[1].contains(" INFO ["), "{}", lines[1]);
    assert!(
        lines[1].ends_with("index opened root=\"/r\""),
        "{}",
        lines[1]
    );
    assert!(lines[2].starts_with("--- devmap mcp end pid "));
    assert!(lines[2].ends_with("(exit 0) ---"));
}

#[test]
fn a_credential_in_an_event_never_reaches_the_file() {
    let dir = scratch("redact");
    let token = format!("ghp_{}", "Zy9Xw8Vu7T".repeat(4));
    let (layer, handle) = start_local(settings(&dir, Role::Serving), "serve").unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(authorization = %format!("token {token}"), "upstream said no");
        tracing::info!("leaked {token} inline");
    });
    handle.finish(0);
    let text = read(&dir, "devmap.log");
    assert!(text.contains("upstream said no"), "{text}");
    assert!(!text.contains(&token), "{text}");
}

#[test]
fn a_full_queue_drops_and_counts_and_never_blocks_the_caller() {
    let (sender, receiver) = std::sync::mpsc::sync_channel::<Message>(1);
    let dropped = AtomicU64::new(0);
    let started = std::time::Instant::now();
    for index in 0..10_000 {
        send(&sender, &dropped, format!("line {index}"));
    }
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(dropped.load(Ordering::Relaxed), 9_999);
    drop(receiver);
    send(&sender, &dropped, "after the writer is gone".into());
    assert_eq!(dropped.load(Ordering::Relaxed), 10_000);
}

#[test]
fn the_writer_reports_dropped_lines_once_in_one_line() {
    let dir = scratch("dropsummary");
    let dropped = Arc::new(AtomicU64::new(7));
    let mut writer = Writer::new(
        settings(&dir, Role::Serving),
        "--- hdr ---".into(),
        Arc::clone(&dropped),
    );
    writer.write_batch(vec!["kept".into()]);
    writer.write_batch(vec!["again".into()]);
    let text = read(&dir, "devmap.log");
    let summaries: Vec<&str> = text.lines().filter(|l| l.contains("dropped")).collect();
    assert_eq!(summaries.len(), 1, "{text}");
    assert!(summaries[0].contains("7 log line(s) dropped"));
    assert_eq!(dropped.load(Ordering::Relaxed), 0);
}

#[test]
fn a_hook_that_logs_nothing_creates_nothing() {
    let dir = scratch("hookquiet").join("not-yet");
    let (layer, handle) = start_local(settings(&dir, Role::Hook), "hook").unwrap();
    drop(layer);
    handle.finish(0);
    assert!(
        !dir.exists(),
        "no directory, no file, for a hook with no line"
    );
}

#[test]
fn a_hook_writes_its_marker_with_its_first_line_and_never_prunes() {
    let dir = scratch("hookline");
    let old = touch(&dir, "devmap.2026-11-01T100000Z.log", 3, at(NOW - 30 * DAY));
    let old_hook = touch(
        &dir,
        "devmap-hook.2026-11-01T100000Z.log",
        3,
        at(NOW - 30 * DAY),
    );
    let (layer, handle) = start_local(settings(&dir, Role::Hook), "hook").unwrap();
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || tracing::warn!("hook said something"));
    handle.finish(1);
    let text = read(&dir, "devmap-hook.log");
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines[0].starts_with("--- devmap hook start pid "), "{text}");
    assert!(lines[1].contains("hook said something"));
    assert!(lines[2].ends_with("(exit 1) ---"));
    assert!(old.exists() && old_hook.exists(), "a hook must not prune");
}

#[test]
fn a_serving_process_prunes_at_startup_and_a_stale_archive_goes() {
    let dir = scratch("serveprune");
    // Written with the real clock's notion of "old": 30 days before now.
    let long_ago = SystemTime::now() - Duration::from_secs(30 * DAY);
    let old = touch(&dir, "devmap.2026-01-01T100000Z.log", 3, long_ago);
    let foreign = touch(&dir, "devcouncil.2026-01-01T100000Z.log", 3, long_ago);
    let (layer, handle) = start_local(settings(&dir, Role::Serving), "serve").unwrap();
    assert!(eventually(|| !old.exists()), "the old archive is pruned");
    assert!(foreign.exists(), "the sibling binary's file is not ours");
    drop(layer);
    handle.finish(0);
}

#[test]
fn the_writer_rotates_a_file_from_an_earlier_day_before_appending() {
    let dir = scratch("writerday");
    let yesterday = SystemTime::now() - Duration::from_secs(DAY + 3600);
    touch(&dir, "devmap.log", 9, yesterday);
    let mut writer = Writer::new(
        settings(&dir, Role::Serving),
        "--- h ---".into(),
        Arc::new(AtomicU64::new(0)),
    );
    writer.write_batch(vec!["today's line".into()]);
    let archives: Vec<String> = names(&dir)
        .into_iter()
        .filter(|name| store::archive_stem(name).is_some())
        .collect();
    assert_eq!(archives.len(), 1, "{:?}", names(&dir));
    assert!(read(&dir, "devmap.log").contains("today's line"));
    assert!(!read(&dir, "devmap.log").contains('x'));
}

#[test]
fn a_writer_notices_another_process_rotated_its_file_and_follows_the_new_one() {
    let dir = scratch("follow");
    let mut writer = Writer::new(
        settings(&dir, Role::Serving),
        "--- h ---".into(),
        Arc::new(AtomicU64::new(0)),
    );
    writer.write_batch(vec!["first".into()]);
    // Another process rotates it away.
    fs::rename(
        dir.join("devmap.log"),
        dir.join("devmap.2026-11-27T100000Z.log"),
    )
    .unwrap();
    writer.write_batch(vec!["second".into()]);
    assert!(read(&dir, "devmap.log").contains("second"));
    assert!(!read(&dir, "devmap.2026-11-27T100000Z.log").contains("second"));
}

// --- reading -----------------------------------------------------------

#[test]
fn tail_reads_across_the_newest_archive_and_the_live_file() {
    let dir = scratch("tail");
    fs::write(dir.join("devmap.2026-11-26T100000Z.log"), "old1\nold2\n").unwrap();
    std::thread::sleep(Duration::from_millis(20));
    fs::write(dir.join("devmap.2026-11-27T100000Z.log"), "a1\na2\na3\n").unwrap();
    fs::write(dir.join("devmap.log"), "l1\nl2\n").unwrap();
    fs::write(dir.join("devmap-hook.log"), "hook\n").unwrap();
    assert_eq!(store::tail(&dir, "devmap", 2).unwrap(), vec!["l1", "l2"]);
    assert_eq!(
        store::tail(&dir, "devmap", 4).unwrap(),
        vec!["a2", "a3", "l1", "l2"]
    );
    assert_eq!(store::tail(&dir, "devmap-hook", 5).unwrap(), vec!["hook"]);
    assert_eq!(store::tail(&dir, "devmap", 99).unwrap().len(), 5);
}

#[test]
fn the_listing_is_newest_first_and_ours_only() {
    let dir = scratch("list");
    touch(&dir, "devmap.log", 5, at(NOW));
    touch(&dir, "devmap.2026-11-20T100000Z.log", 5, at(NOW - 5 * DAY));
    touch(&dir, "devmap-hook.log", 5, at(NOW - DAY));
    touch(&dir, "devcouncil.log", 5, at(NOW));
    let (files, capped) = store::list(&dir, 100).unwrap();
    let order: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(
        order,
        vec![
            "devmap.log",
            "devmap-hook.log",
            "devmap.2026-11-20T100000Z.log"
        ]
    );
    assert_eq!(files[0].kind, Kind::Live);
    assert_eq!(files[2].kind, Kind::Archive);
    assert!(!capped);
    let (_, capped) = store::list(&dir, 2).unwrap();
    assert!(capped, "a listing cut at the entry bound says so");
}
