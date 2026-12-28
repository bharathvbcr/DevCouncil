//! Subprocess integration tests for CLI query session attribution, text-mode
//! null honesty, origin-split session reports, and live-log cap warnings.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use devmap_serve::session_log::{
    live_log_path, queried_dir, read_live, session_file_stem, sessions_dir, HOST_SESSION_ENV,
    MAX_ROW_BYTES, MAX_SESSION_BYTES,
};
use serde_json::Value;

fn scratch(label: &str) -> (PathBuf, PathBuf) {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base = std::env::temp_dir().join(format!(
        "devmap-cli-attr-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&base);
    let repo = base.join("repo");
    let home = base.join("home");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let repo = repo.canonicalize().unwrap_or(repo);
    let home = home.canonicalize().unwrap_or(home);
    (repo, home)
}

/// The caller's `PATH` without any directory that holds a `devmap`.
///
/// `doctor` compares the running binary with every `devmap` it finds on
/// `PATH`, and `--fail-on-warnings` turns a skew (or a hash it could not finish
/// inside its budget) into a failure. These tests are about session telemetry,
/// so an installed `devmap` on the developer's `PATH` (which `ci:local`'s
/// selector step requires) must not decide them.
fn path_without_installed_devmap() -> std::ffi::OsString {
    let exe = format!("devmap{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::join_paths(std::env::split_paths(&path).filter(|dir| !dir.join(&exe).exists()))
        .expect("PATH entries came from split_paths")
}

fn devmap_cmd(repo: &Path, home: &Path, session_id: Option<&str>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_devmap"));
    cmd.current_dir(repo)
        .env("PATH", path_without_installed_devmap())
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("XDG_STATE_HOME", home.join("state"))
        .env("DEVMAP_LOG_DIR", home.join("logs"))
        .env_remove(HOST_SESSION_ENV);
    if let Some(id) = session_id {
        cmd.env(HOST_SESSION_ENV, id);
    }
    cmd
}

fn run_devmap(repo: &Path, home: &Path, session_id: Option<&str>, args: &[&str]) -> Output {
    devmap_cmd(repo, home, session_id)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("devmap {args:?}: {e}"))
}

fn parse_one_json(output: &Output, context: &str) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or_else(|| {
        panic!(
            "{context}: empty stdout; stderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    serde_json::from_str(line).unwrap_or_else(|e| panic!("{context}: invalid json {e}: {line}"))
}

fn build_fixture_repo(repo: &Path, home: &Path) -> PathBuf {
    std::fs::write(
        repo.join("app.py"),
        "def helper():\n    return 1\n\ndef entry():\n    return helper()\n",
    )
    .unwrap();
    let build = run_devmap(repo, home, None, &["--json", "build", "."]);
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );
    let status = parse_one_json(
        &run_devmap(repo, home, None, &["--json", "status"]),
        "status",
    );
    let raw = PathBuf::from(status["db_path"].as_str().expect("db_path"));
    if raw.is_absolute() {
        raw
    } else {
        repo.join(raw.strip_prefix(".").unwrap_or(&raw))
    }
}

#[test]
fn cli_query_with_session_id_writes_marker_and_origin_cli_rows() {
    let (repo, home) = scratch("with-session");
    let db = build_fixture_repo(&repo, &home);
    let sid = "sess-cli-attr-01";

    // --json query records structured boolean honesty.
    let json_out = run_devmap(&repo, &home, Some(sid), &["--json", "search", "entry"]);
    assert!(
        json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&json_out.stderr)
    );

    // Text-mode query records null honesty.
    let text_out = run_devmap(&repo, &home, Some(sid), &["deps", "entry"]);
    assert!(
        text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&text_out.stderr)
    );

    let marker = queried_dir(&db).join(format!("q.{}", session_file_stem(sid)));
    assert!(
        marker.is_file(),
        "expected queried marker at {}",
        marker.display()
    );

    let ledger = read_live(&db).unwrap();
    assert_eq!(ledger.malformed, 0);
    assert_eq!(ledger.records.len(), 2, "{:?}", ledger.records);

    let json_row = &ledger.records[0];
    assert_eq!(json_row["origin"], "cli");
    assert_eq!(json_row["session_id"], sid);
    assert_eq!(json_row["tool"], "devmap_search");
    assert_eq!(json_row["truncated"], false);
    assert!(json_row["walk_incomplete"].is_null());
    assert_eq!(json_row["empty"], false);

    let text_row = &ledger.records[1];
    assert_eq!(text_row["origin"], "cli");
    assert_eq!(text_row["session_id"], sid);
    assert_eq!(text_row["tool"], "devmap_dependencies");
    assert!(text_row["truncated"].is_null(), "{text_row:?}");
    assert!(text_row["walk_incomplete"].is_null(), "{text_row:?}");
    assert!(text_row["empty"].is_null(), "{text_row:?}");

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn cli_query_without_session_id_is_logged_unattributed_and_exits_zero() {
    let (repo, home) = scratch("no-session");
    let db = build_fixture_repo(&repo, &home);

    let unset_out = run_devmap(&repo, &home, None, &["--json", "search", "entry"]);
    assert!(
        unset_out.status.success(),
        "{}",
        String::from_utf8_lossy(&unset_out.stderr)
    );
    let blank_out = run_devmap(&repo, &home, Some("   \t\n "), &["search", "entry"]);
    assert!(
        blank_out.status.success(),
        "{}",
        String::from_utf8_lossy(&blank_out.stderr)
    );

    // Both rows land, from the CLI, with no session: the prompt nudge keys its
    // silence on unattributed rows, so dropping them would have it tell a host
    // that cannot name its sessions that it never queried.
    let rows = read_live(&db).expect("live log").records;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for row in &rows {
        assert_eq!(row["origin"], "cli", "{row:?}");
        assert!(
            row.get("session_id").is_none_or(Value::is_null),
            "an unset or blank id must not be recorded as a session: {row:?}"
        );
    }
    // No session, so no per-session queried marker either.
    let queried = queried_dir(&db);
    assert!(
        !queried.exists() || std::fs::read_dir(&queried).unwrap().next().is_none(),
        "no queried marker without a session id"
    );

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn cli_query_survives_unwritable_sessions_and_capped_log_within_budget() {
    let (repo, home) = scratch("fail-open");
    let db = build_fixture_repo(&repo, &home);
    let sess = sessions_dir(&db);
    std::fs::create_dir_all(&sess).unwrap();

    // Capped live.jsonl: query must still exit 0 promptly.
    let log = live_log_path(&db);
    std::fs::write(&log, vec![b' '; MAX_SESSION_BYTES as usize]).unwrap();
    let started = Instant::now();
    let capped_out = run_devmap(
        &repo,
        &home,
        Some("sess-capped"),
        &["--json", "search", "entry"],
    );
    let elapsed = started.elapsed();
    assert!(
        capped_out.status.success(),
        "{}",
        String::from_utf8_lossy(&capped_out.stderr)
    );
    assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Root bypasses directory mode bits, so skip the chmod assertion when euid == 0.
        if unsafe { libc::geteuid() } != 0 {
            let _ = std::fs::remove_file(&log);
            std::fs::set_permissions(&sess, std::fs::Permissions::from_mode(0o555)).unwrap();
            let started = Instant::now();
            let unwritable_out = run_devmap(
                &repo,
                &home,
                Some("sess-unwritable"),
                &["--json", "search", "entry"],
            );
            let elapsed = started.elapsed();
            std::fs::set_permissions(&sess, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert!(
                unwritable_out.status.success(),
                "{}",
                String::from_utf8_lossy(&unwritable_out.stderr)
            );
            assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");
        }
    }

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn session_report_counts_cli_and_mcp_and_splits_origins() {
    let (repo, home) = scratch("report-origins");
    let db = build_fixture_repo(&repo, &home);

    // Seed one MCP query row (no origin key).
    devmap_serve::session_log::append_query(
        &db,
        Some("sess-mix"),
        "devmap_search",
        None,
        Some(&serde_json::json!({"items": [{"name": "entry"}]})),
        None,
        2,
    );

    // Run one CLI query under the same session.
    let cli_out = run_devmap(
        &repo,
        &home,
        Some("sess-mix"),
        &["--json", "search", "entry"],
    );
    assert!(
        cli_out.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_out.stderr)
    );

    let report_out = run_devmap(&repo, &home, None, &["--json", "session-report"]);
    assert!(
        report_out.status.success(),
        "{}",
        String::from_utf8_lossy(&report_out.stderr)
    );
    let report = parse_one_json(&report_out, "session-report");
    assert_eq!(report["query_count"], 2, "{report}");
    assert_eq!(
        report["queries_by_origin"],
        serde_json::json!({"cli": 1, "mcp": 1}),
        "{report}"
    );
    assert_eq!(
        report["tools"]["devmap_search"]["by_origin"],
        serde_json::json!({"cli": 1, "mcp": 1}),
        "{report}"
    );

    let stamp = report["stamp"].as_str().expect("stamp");
    let md = std::fs::read_to_string(sessions_dir(&db).join(format!("{stamp}.md"))).unwrap();
    assert!(md.contains("- queries_by_origin: cli: 1, mcp: 1"), "{md}");
    assert!(
        md.contains("| `devmap_search` | 2 | cli: 1, mcp: 1 |"),
        "{md}"
    );

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn status_and_doctor_report_session_log_warning_at_cap_and_null_below() {
    let (repo, home) = scratch("cap-status-doctor");
    let db = build_fixture_repo(&repo, &home);
    let log = live_log_path(&db);

    // Missing live.jsonl -> null warning.
    let status_missing = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "status"]),
        "status missing log",
    );
    assert!(
        status_missing["session_log_warning"].is_null(),
        "{status_missing}"
    );
    assert_eq!(status_missing["query_ready"], true, "{status_missing}");
    assert_eq!(status_missing["is_fresh"], true, "{status_missing}");
    assert!(
        status_missing["degraded_reason"].is_null(),
        "{status_missing}"
    );

    let doctor_missing = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "doctor"]),
        "doctor missing log",
    );
    assert!(
        doctor_missing["session_log_warning"].is_null(),
        "{doctor_missing}"
    );

    // Room left for the longest row -> null warning. (One byte short of the cap
    // is not "below": the appender refuses every row there, so it warns.)
    std::fs::create_dir_all(log.parent().unwrap()).unwrap();
    let roomy = MAX_SESSION_BYTES - MAX_ROW_BYTES as u64 - 1;
    std::fs::write(&log, vec![b' '; roomy as usize]).unwrap();
    let status_below = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "status"]),
        "status below cap",
    );
    assert!(
        status_below["session_log_warning"].is_null(),
        "{status_below}"
    );
    let doctor_below = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "doctor"]),
        "doctor below cap",
    );
    assert!(
        doctor_below["session_log_warning"].is_null(),
        "{doctor_below}"
    );

    // Too full for the longest row -> non-null warning.
    std::fs::write(&log, vec![b' '; (MAX_SESSION_BYTES - 1) as usize]).unwrap();
    let status_full = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "status"]),
        "status one byte short of cap",
    );
    assert!(
        status_full["session_log_warning"].is_string(),
        "{status_full}"
    );

    // At cap (MAX_SESSION_BYTES) -> non-null warning, query_ready/is_fresh/degraded_reason unchanged.
    std::fs::write(&log, vec![b' '; MAX_SESSION_BYTES as usize]).unwrap();
    let status_cap = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "status"]),
        "status at cap",
    );
    let sw = status_cap["session_log_warning"]
        .as_str()
        .expect("status session_log_warning should be non-null at cap");
    assert!(sw.contains(&live_log_suffix()), "{sw}");
    assert!(sw.contains(&MAX_SESSION_BYTES.to_string()), "{sw}");
    assert!(sw.contains("devmap session-report"), "{sw}");
    assert_eq!(status_cap["query_ready"], true, "{status_cap}");
    assert_eq!(status_cap["is_fresh"], true, "{status_cap}");
    assert!(status_cap["degraded_reason"].is_null(), "{status_cap}");

    let doctor_cap = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "doctor"]),
        "doctor at cap",
    );
    let dw = doctor_cap["session_log_warning"]
        .as_str()
        .expect("doctor session_log_warning should be non-null at cap");
    assert!(dw.contains(&live_log_suffix()), "{dw}");
    assert!(dw.contains(&MAX_SESSION_BYTES.to_string()), "{dw}");
    assert!(dw.contains("devmap session-report"), "{dw}");

    // With explicit `--root`, the warning carries the full resolved path.
    let status_rooted = parse_one_json(
        &run_devmap(
            &repo,
            &home,
            None,
            &["--root", repo.to_str().unwrap(), "--json", "status"],
        ),
        "status --root at cap",
    );
    let srw = status_rooted["session_log_warning"]
        .as_str()
        .expect("status --root session_log_warning should be non-null at cap");
    assert!(srw.contains(&log.display().to_string()), "{srw}");

    // Rotating clears the warning.
    let report_out = run_devmap(&repo, &home, None, &["--json", "session-report"]);
    assert!(report_out.status.success());
    let status_after = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "status"]),
        "status after rotate",
    );
    assert!(
        status_after["session_log_warning"].is_null(),
        "{status_after}"
    );

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn doctor_warns_on_zero_query_session_reports_and_stays_read_only() {
    let (repo, home) = scratch("doctor-zero-query");
    let db = build_fixture_repo(&repo, &home);

    // Before any session reports exist, doctor returns null and does not create sessions/.
    assert!(!sessions_dir(&db).exists());
    let before = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "doctor"]),
        "doctor before reports",
    );
    assert!(before["session_telemetry_warning"].is_null(), "{before}");
    assert!(
        !sessions_dir(&db).exists(),
        "doctor must stay read-only and never create sessions/"
    );

    // Generate a zero-query session report.
    let report_out = run_devmap(
        &repo,
        &home,
        None,
        &["--json", "session-report", "--session-id", "quiet-sess"],
    );
    assert!(
        report_out.status.success(),
        "{}",
        String::from_utf8_lossy(&report_out.stderr)
    );

    let after = parse_one_json(
        &run_devmap(&repo, &home, None, &["--json", "doctor"]),
        "doctor after zero-query report",
    );
    let warning = after["session_telemetry_warning"]
        .as_str()
        .expect("expected session_telemetry_warning after zero-query session report");
    assert!(warning.contains("1 of the 1"), "{warning}");
    assert!(warning.contains("zero DevMap queries"), "{warning}");

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

#[test]
fn doctor_treats_unattributed_cli_queries_as_activity() {
    let (repo, home) = scratch("doctor-unattributed-query");
    let _db = build_fixture_repo(&repo, &home);

    // Run a CLI query without CLAUDE_CODE_SESSION_ID (unattributed query).
    let query_out = run_devmap(&repo, &home, None, &["--json", "search", "entry"]);
    assert!(
        query_out.status.success(),
        "{}",
        String::from_utf8_lossy(&query_out.stderr)
    );

    // End a host session whose ID was never exported to the query process.
    let report_out = run_devmap(
        &repo,
        &home,
        None,
        &["--json", "session-report", "--session-id", "cursor-sess"],
    );
    assert!(
        report_out.status.success(),
        "{}",
        String::from_utf8_lossy(&report_out.stderr)
    );
    let report = parse_one_json(&report_out, "session-report");
    assert_eq!(report["session_query_count"].as_u64(), Some(0), "{report}");
    assert!(
        report["unattributed_query_count"].as_u64().unwrap_or(0) > 0,
        "{report}"
    );

    // Doctor with --fail-on-warnings must succeed with a null session_telemetry_warning.
    let doctor_out = run_devmap(
        &repo,
        &home,
        None,
        &["--json", "doctor", "--fail-on-warnings"],
    );
    let doctor = parse_one_json(&doctor_out, "doctor after unattributed query");
    // These describe the machine, not this repository: `stale_server` every
    // devmap server running on it, `git_version` the git installed on it.
    const HOST_CODES: [&str; 2] = ["stale_server", "git_version"];
    let only_host_findings = doctor["diagnostics"].as_array().is_some_and(|found| {
        !found.is_empty()
            && found.iter().all(|entry| {
                entry["code"]
                    .as_str()
                    .is_some_and(|code| HOST_CODES.contains(&code))
            })
    });
    assert!(
        doctor_out.status.success() || only_host_findings,
        "expected doctor --fail-on-warnings to succeed; payload={doctor}; stderr={}",
        String::from_utf8_lossy(&doctor_out.stderr)
    );
    assert!(
        doctor["session_telemetry_warning"].is_null(),
        "expected null session_telemetry_warning: {doctor}"
    );

    let _ = std::fs::remove_dir_all(repo.parent().unwrap());
}

/// The live log's file name under its sessions directory, as the platform
/// spells a path: the warning names the file with the native separator.
fn live_log_suffix() -> String {
    std::path::Path::new("sessions")
        .join("live.jsonl")
        .display()
        .to_string()
}
