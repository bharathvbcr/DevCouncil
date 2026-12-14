#![cfg(unix)]

use dc_build_info::{bounded_git, build_id, dirty_env, dirty_state};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn fake_git(tag: &str, body: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "dc-build-info-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("git");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (dir, script)
}

fn run(script: &Path, args: &[&str], bound: Duration) -> (Option<String>, Duration) {
    let started = Instant::now();
    let out = bounded_git(&OsString::from(script), Path::new("."), args, bound);
    (out, started.elapsed())
}

#[test]
fn a_git_that_never_answers_is_unknown_within_its_bound() {
    let (dir, script) = fake_git("hang", "exec sleep 300");
    let started = Instant::now();
    let dirty = dirty_state(
        &OsString::from(&script),
        Path::new("."),
        Duration::from_millis(400),
    );
    let elapsed = started.elapsed();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(dirty, None, "an unreadable tree is unknown, not clean");
    assert!(
        elapsed < Duration::from_secs(5),
        "the read outlived its bound: {elapsed:?}"
    );
}

#[test]
fn a_timed_out_child_is_killed_not_left_running() {
    let (dir, script) = fake_git("reap", "echo $$ > \"$0.pid\"\nexec sleep 300");
    let (out, _) = run(&script, &["status"], Duration::from_millis(300));
    assert_eq!(out, None);
    let pid: u32 = std::fs::read_to_string(dir.join("git.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let alive = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(!alive, "the timed-out git (pid {pid}) is still running");
}

#[test]
fn reads_pass_fsmonitor_off_and_no_optional_locks() {
    let (dir, script) = fake_git("args", "echo \"$@\"");
    let (out, _) = run(&script, &["status", "--porcelain"], Duration::from_secs(5));
    let _ = std::fs::remove_dir_all(&dir);
    let out = out.expect("a git that answers is read");
    assert!(
        out.starts_with("-c core.fsmonitor=false --no-optional-locks -C "),
        "unexpected git arguments: {out}"
    );
    assert!(out.ends_with("status --porcelain"), "{out}");
}

#[test]
fn a_git_that_answers_gives_clean_and_dirty() {
    let (dir, clean) = fake_git("clean", "exit 0");
    let (dir2, dirty) = fake_git("dirty", "echo ' M src/main.rs'");
    let (dir3, failing) = fake_git("fail", "exit 128");
    let b = Duration::from_secs(5);
    let seen = (
        dirty_state(&OsString::from(&clean), Path::new("."), b),
        dirty_state(&OsString::from(&dirty), Path::new("."), b),
        dirty_state(&OsString::from(&failing), Path::new("."), b),
    );
    for d in [dir, dir2, dir3] {
        let _ = std::fs::remove_dir_all(d);
    }
    assert_eq!(seen, (Some(false), Some(true), None));
}

#[test]
fn output_larger_than_a_pipe_buffer_is_read_in_full() {
    let (dir, script) = fake_git(
        "big",
        "yes xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx | head -c 1000000",
    );
    let (out, _) = run(&script, &["status"], Duration::from_secs(10));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.expect("answered").len() >= 999_000);
}

#[test]
fn the_dirty_env_names_the_unknown_state() {
    assert_eq!(dirty_env(Some(false)), "0");
    assert_eq!(dirty_env(Some(true)), "1");
    assert_eq!(dirty_env(None), "unknown");
}

#[test]
fn the_build_id_names_what_was_and_was_not_read() {
    assert_eq!(build_id(Some("abc"), Some(false)), "abc");
    assert_eq!(build_id(Some("abc"), Some(true)), "abc-dirty");
    assert_eq!(build_id(Some("abc"), None), "abc-dirty-unknown");
    assert_eq!(build_id(None, None), "unknown");
}
