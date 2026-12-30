//! Cross-host `devmap hook` conformance: Claude, Cursor, and Codex stdin shapes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;

const DEVMAP: &str = env!("CARGO_BIN_EXE_devmap");

/// Whether `text` names `path` as written or canonical (a `\\?\` verbatim
/// path with long names on Windows, `/private/var` on macOS).
fn names(text: &str, path: &Path) -> bool {
    if text.contains(&path.display().to_string()) {
        return true;
    }
    let Ok(canonical) = path.canonicalize() else {
        return false;
    };
    let shown = canonical.display().to_string();
    text.contains(shown.trim_prefix(r"\\?\"))
}

fn scratch(tag: &str) -> PathBuf {
    crate::testdir::create(&format!("hook-conf-{tag}"))
}

fn seed_store(root: &Path) {
    std::fs::create_dir_all(root.join(".devcouncil/codeintel")).unwrap();
    // An empty database: `is_file` is true, which is all post-tool-use asks
    // before spawning a build, and session-start's probe can build it. Not one
    // byte, which SQLite reads as empty on Unix only and as damage on Windows.
    std::fs::write(root.join(".devcouncil/codeintel/devmap.sqlite"), b"").unwrap();
}

/// A store `status` will call `query_ready`. Required for PreToolUse, which
/// stays silent unless the index can actually answer.
fn seed_queryable(root: &Path) {
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    let build = Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "tiny build must succeed: {}",
        String::from_utf8_lossy(&build.stderr)
    );
}

struct HookRun {
    code: Option<i32>,
    #[allow(dead_code)]
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

fn run_hook(event: &str, stdin: &[u8], extra: &[&str]) -> HookRun {
    run_hook_without(event, stdin, extra, &[])
}

/// [`run_hook`] with `unset` removed from the child's environment.
fn run_hook_without(event: &str, stdin: &[u8], extra: &[&str], unset: &[&str]) -> HookRun {
    let started = Instant::now();
    let mut command = Command::new(DEVMAP);
    for key in unset {
        command.env_remove(key);
    }
    let mut child = command
        .args(extra)
        .arg("hook")
        .arg(event)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hook");
    {
        let mut pipe = child.stdin.take().unwrap();
        pipe.write_all(stdin).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    HookRun {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        elapsed: started.elapsed(),
    }
}

/// What a hook process costs before it does any work: launch, load and an
/// immediate exit on a payload (`{}`) that names no repository. The minimum
/// of three runs after a warm-up, so it is the runner's floor, never inflated
/// by one slow start.
///
/// The latency tests below hold the hook's *own* work to their bound by
/// subtracting this. Their claim is that the hook returns without waiting for
/// the build it detaches; the bound is on that. Starting the ~110 MB debug
/// binary is the runner's cost, not the hook's: windows-latest failed this
/// at 204 ms of wall clock that included creating the process, and the same
/// binary's cold loader cost is recorded at ~950 ms on a loaded Mac (see
/// `cursor_payload_selects_file_path_root`).
///
/// `{}` resolves no root from the payload, and the project-directory
/// variables (the selector's last tier) are removed, so these runs detach
/// nothing whatever session the tests run under: the subtraction never
/// cancels the detach it is there to isolate.
fn idle_hook_cost() -> Duration {
    const UNSET: &[&str] = &["CLAUDE_PROJECT_DIR", "CURSOR_PROJECT_DIR"];
    let idle = || run_hook_without("post-tool-use", b"{}", &[], UNSET);
    let _ = idle();
    (0..3).map(|_| idle().elapsed).min().expect("three runs")
}

#[test]
fn empty_and_malformed_stdin_exit_zero() {
    let empty = run_hook("post-tool-use", b"", &[]);
    assert_eq!(empty.code, Some(0), "{}", empty.stderr);
    assert!(
        empty.stdout.trim().is_empty(),
        "empty stdin must emit no permission-shaped stdout: {:?}",
        empty.stdout
    );
    let bad = run_hook("post-tool-use", b"{not-json", &[]);
    assert_eq!(bad.code, Some(0), "{}", bad.stderr);
    assert!(bad.stderr.contains("malformed") || bad.stderr.contains("no-op"));
    assert!(bad.stdout.trim().is_empty(), "{:?}", bad.stdout);
}

/// Exit 2 blocks the agent. Hostile stdin that never names a repository — and
/// bytes that are not UTF-8 at all — must stay exit 0 with an empty stdout.
#[test]
fn hostile_stdin_without_a_repo_emits_no_permission_decision() {
    let oversized = {
        let mut payload = String::from("{\"tool_name\":\"Read\",\"pad\":\"");
        payload.push_str(&"x".repeat(1024 * 1024 + 64));
        payload.push_str("\"}");
        payload.into_bytes()
    };
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("non-utf8", b"{\"cwd\":\"\xff/nowhere\"}".to_vec()),
        ("json null", b"null".to_vec()),
        ("json array", b"[]".to_vec()),
        ("json string", b"\"not-an-object\"".to_vec()),
        ("no cwd", br#"{"tool_name":"Read"}"#.to_vec()),
        (
            "nonexistent cwd",
            br#"{"tool_name":"Read","cwd":"/nonexistent/devmap/hostile"}"#.to_vec(),
        ),
        ("oversized", oversized),
    ];
    for (label, stdin) in cases {
        for event in ["post-tool-use", "pre-tool-use", "session-start"] {
            let run = run_hook(event, &stdin, &[]);
            assert_ne!(
                run.code,
                Some(2),
                "{label}/{event}: exit 2 blocks the tool call; stderr={}",
                run.stderr
            );
            assert_eq!(
                run.code,
                Some(0),
                "{label}/{event}: expected exit 0; stderr={}",
                run.stderr
            );
            assert!(
                run.stdout.trim().is_empty(),
                "{label}/{event}: must emit no permission-shaped stdout, got {:?}",
                run.stdout
            );
        }
    }
}

#[test]
fn clap_error_inside_hook_exits_one_never_two() {
    let out = Command::new(DEVMAP)
        .args(["hook", "not-a-real-event"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(1),
        "hook clap/usage failures must be exit 1, never 2 (block): stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The exit code was the only thing checked here, and stderr appeared solely
    // inside that message — so a hook that failed in total silence passed. It
    // did: `diagnostic` hands the line to an asynchronous writer and the
    // failing path ends in `std::process::exit`, which waits for nothing, so
    // every non-zero hook exit reached the host with empty stderr.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not-a-real-event"),
        "a failing hook must say why, naming the event it rejected; got {stderr:?}"
    );
}

#[test]
fn cursor_payload_selects_file_path_root() {
    // Warm the hook path before timing it.
    //
    // Measured 2026-09-13: the *first* `post-tool-use` in a fresh test process
    // costs ~950 ms and every one after it ~45 ms — same binary, same payload,
    // a fresh root each time. `--version` on the same binary is 8 ms, so it is
    // not process startup; it is demand-paging the hook path's working set out
    // of a 110 MB debug binary on a machine under memory pressure. Interleaved
    // against the installed 0.2.1 release the warm cost is identical
    // (25-63 ms vs 34-83 ms), so there is nothing here to catch.
    //
    // The 500 ms bound below is unchanged. What changes is that it now measures
    // the hook rather than the loader — which is what its message claims. The
    // sibling `post_tool_use_returns_under_200ms_while_detached` survives a
    // *tighter* 200 ms bound only because it runs a full `devmap build` first
    // and warms the same pages by accident; this does it on purpose and for the
    // cost of one no-op hook.
    // An empty payload: no root resolves, nothing is detached, and the hook
    // still walks the code path being timed below.
    let _ = run_hook("post-tool-use", b"{}", &[]);

    let root = scratch("cursor");
    seed_store(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    let file = root.join("src/a.rs");
    std::fs::write(&file, "fn a() {}").unwrap();
    let payload = json!({
        "workspace_roots": [root.to_string_lossy()],
        "tool_input": {"file_path": file.to_string_lossy()},
    });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    // Detached build may fail on a fake sqlite; the hook itself must still
    // return quickly with exit 0.
    assert!(
        run.elapsed < Duration::from_millis(500),
        "post-tool-use must return fast: {:?}",
        run.elapsed
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn cursor_file_path_does_not_detach_build_sibling_workspace_roots() {
    // Stress-pass regression: Manvi file_path used to acquire hook-build.running
    // on DevCouncil, GitPulse, MarkDev, and Manvi because select_roots unioned
    // file_path with every workspace_roots entry.
    //
    // Sibling codeintel dirs are made read-only so a mistaken detach_build
    // fails the hook (exit 1). First-tier file_path selection only touches
    // Manvi and stays exit 0.
    let base = scratch("cursor-union");
    let manvi = base.join("Manvi");
    let siblings = [
        base.join("DevCouncil"),
        base.join("GitPulse"),
        base.join("MarkDev"),
    ];
    seed_store(&manvi);
    for sibling in &siblings {
        seed_store(sibling);
        let codeintel = sibling.join(".devcouncil/codeintel");
        let mut perms = std::fs::metadata(&codeintel).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&codeintel, perms).unwrap();
    }
    std::fs::create_dir_all(manvi.join("src")).unwrap();
    let file = manvi.join("src/a.rs");
    std::fs::write(&file, "fn a() {}").unwrap();

    let mut workspace_roots = Vec::new();
    for sibling in &siblings {
        workspace_roots.push(sibling.to_string_lossy().into_owned());
    }
    workspace_roots.push(manvi.to_string_lossy().into_owned());
    let payload = json!({
        "workspace_roots": workspace_roots,
        "tool_input": {"file_path": file.to_string_lossy()},
    });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(
        run.code,
        Some(0),
        "file_path must select Manvi alone; unioning siblings hits read-only lock dirs: {}",
        run.stderr
    );

    for sibling in &siblings {
        let codeintel = sibling.join(".devcouncil/codeintel");
        let mut perms = std::fs::metadata(&codeintel).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        let _ = std::fs::set_permissions(&codeintel, perms);
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn claude_payload_uses_cwd() {
    let root = scratch("claude");
    seed_store(&root);
    let payload = json!({ "cwd": root.to_string_lossy() });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn codex_apply_patch_selects_paths_from_command() {
    let root = scratch("codex");
    seed_store(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/a.rs"), "fn a() {}").unwrap();
    let payload = json!({
        "cwd": root.to_string_lossy(),
        "tool_name": "apply_patch",
        "tool_input": {
            "command": format!(
                "*** Begin Patch\n*** Update File: {}\n@@\n+fn a() {{}}\n*** End Patch",
                root.join("src/a.rs").display()
            )
        }
    });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn post_tool_use_returns_under_200ms_while_detached() {
    let root = scratch("latency");
    // Real tiny repo so a detached build has something to do.
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    let build = Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    // Measured before the timed run, so it also warms the loader for it.
    let idle = idle_hook_cost();
    // Touch a file so the next build has work.
    std::fs::write(root.join("a.py"), "def a():\n    return 2\n").unwrap();
    let payload = json!({ "cwd": root.to_string_lossy() });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let work = run.elapsed.saturating_sub(idle);
    assert!(
        work < Duration::from_millis(200),
        "expected <200ms of hook work, got {work:?} ({:?} wall, {idle:?} of it launching a hook that does nothing)",
        run.elapsed
    );
    // Detached build lock should exist briefly (or already cleaned).
    let _ = std::fs::remove_dir_all(&root);
}

/// A shell payload is held to the same budget as an edit, and to the same
/// silence: it names no edited file, so it carries no blast note either.
#[test]
fn a_shell_post_tool_use_returns_under_200ms_and_says_nothing() {
    let root = scratch("latency-shell");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    let build = Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    // Warms the loader and the page cache too, so the timed runs measure the hook.
    let idle = idle_hook_cost();
    std::fs::write(root.join("a.py"), "def a():\n    return 2\n").unwrap();
    for command in ["git merge feature", "git status", "printf x > a.py"] {
        let payload = json!({
            "cwd": root.to_string_lossy(),
            "tool_name": "Bash",
            "tool_input": {"command": command},
        });
        let run = run_hook(
            "post-tool-use",
            serde_json::to_string(&payload).unwrap().as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "{command}: {}", run.stderr);
        let work = run.elapsed.saturating_sub(idle);
        assert!(
            work < Duration::from_millis(200),
            "{command}: expected <200ms of hook work, got {work:?} ({:?} wall, {idle:?} of it launching a hook that does nothing)",
            run.elapsed
        );
        assert!(
            run.stdout.trim().is_empty(),
            "{command}: a shell payload has no blast to report: {}",
            run.stdout
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// End to end, with the real binary: a file written by the shell reaches the
/// index through a Bash PostToolUse alone, with no Edit payload and no
/// SessionStart, and the generation moves on.
#[test]
fn a_shell_write_reaches_the_index_through_a_bash_post_tool_use_alone() {
    let root = scratch("shell-e2e");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    let devmap = |args: &[&str]| {
        Command::new(DEVMAP)
            .args(args)
            .current_dir(&root)
            .output()
            .unwrap()
    };
    assert!(devmap(&["--json", "build", "."]).status.success());
    let status = || -> serde_json::Value {
        let out = devmap(&["--json", "status"]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        serde_json::from_str(text.trim())
            .ok()
            .or_else(|| {
                text.lines()
                    .find_map(|line| serde_json::from_str(line).ok())
            })
            .unwrap_or_else(|| panic!("status is not JSON: {text}"))
    };
    let before = status();
    assert_eq!(before["is_fresh"], true, "{before}");
    let generation = before["generation_id"].as_u64().unwrap();

    // The shell writes a new file; nothing tells the index.
    std::fs::write(root.join("b.py"), "def b():\n    return 2\n").unwrap();
    assert_eq!(status()["is_fresh"], false, "the write must read as drift");

    let payload = json!({
        "cwd": root.to_string_lossy(),
        "tool_name": "Bash",
        "tool_input": {"command": "printf 'def b():\\n    return 2\\n' > b.py"},
    });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);

    let deadline = Instant::now() + Duration::from_secs(30);
    let after = loop {
        let now = status();
        if now["is_fresh"] == true || Instant::now() > deadline {
            break now;
        }
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(
        after["is_fresh"], true,
        "the index never caught up: {after}"
    );
    assert!(
        after["generation_id"].as_u64().unwrap() > generation,
        "the generation did not advance: {after}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The hook's detached build must index the repository it names, from anywhere.
///
/// `detach_build` spawns `devmap --root <project> build` from whatever
/// directory the agent happens to be in, with stdout and stderr on /dev/null.
/// `build` read the repository from its *positional* path while `cli.db()`
/// resolved the store from `--root`, so the child aborted with "DevMap store
/// belongs to worktree X, not Y" and the index silently stopped following the
/// tree — every hook still exiting 0.
///
/// The cwd here is deliberately NOT the repository: that is the only
/// configuration in which the bug appears, and it is the configuration hooks
/// always run in.
#[test]
fn a_root_pinned_build_indexes_that_root_from_another_directory() {
    let root = scratch("rootbuild");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let before = generation_id(&root).expect("a built store reports a generation");
    std::fs::write(root.join("a.py"), "def a():\n    return 2\n").unwrap();

    let elsewhere = scratch("rootbuild-cwd");
    std::fs::create_dir_all(&elsewhere).unwrap();
    let out = Command::new(DEVMAP)
        .arg("--root")
        .arg(&root)
        .arg("build")
        .current_dir(&elsewhere)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "--root must name the repository to build: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = generation_id(&root).expect("status after build");
    assert!(
        after > before,
        "the build reported success without advancing the index ({before} -> {after})"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&elsewhere);
}

/// The generation the store is currently on, or `None` before the first build.
///
/// Generations are the ledger a build cannot avoid writing, which is what makes
/// "how many builds actually ran" observable from outside those processes.
fn generation_id(root: &Path) -> Option<u64> {
    let out = Command::new(DEVMAP)
        .args(["--root"])
        .arg(root)
        .args(["--json", "status"])
        .output()
        .expect("status");
    let text = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    value.get("generation_id")?.as_u64()
}

/// Whether a hook's detached build holds its lock. The hook takes it before it
/// returns, and it goes when the build is over.
fn build_lock_is_held(root: &Path) -> bool {
    [".devmap", ".devcouncil"].iter().any(|state| {
        root.join(state)
            .join("codeintel/hook-build.running")
            .exists()
    })
}

/// Wait until no build runs and no further generations appear, so the count
/// below is final.
///
/// Builds are detached: the hooks return long before their children do. An
/// unchanged generation alone does not say they are done, because on a busy
/// machine the first build takes longer than any short wait. Bounded so a wedged
/// child fails this test rather than hanging the suite.
fn wait_for_quiescence(root: &Path) -> u64 {
    let overall = Instant::now();
    let mut last = generation_id(root).unwrap_or(0);
    let mut stable_since = Instant::now();
    while overall.elapsed() < Duration::from_secs(90) {
        thread::sleep(Duration::from_millis(200));
        let now = generation_id(root).unwrap_or(last);
        if now != last || build_lock_is_held(root) {
            last = now;
            stable_since = Instant::now();
        } else if stable_since.elapsed() >= Duration::from_secs(2) {
            break;
        }
    }
    last
}

/// Twenty concurrent hooks must produce ONE build, not twenty.
///
/// The predecessor of this test fired exactly this burst and asserted only that
/// each hook exited 0 — which twenty concurrent builds satisfy precisely as well
/// as one. Its name claimed coalescing and its body never looked, so the lock
/// could record the *hook's* pid — a process that exits within milliseconds of
/// spawning the build — and every following hook read the lock as abandoned,
/// deleted it, and started another build, all under a green suite.
///
/// The ceiling is deliberately loose. The point is not to pin an exact number,
/// which timing makes unstable, but to separate "the lock held" from "the lock
/// did nothing": measured on this tree the fixed path writes 1-2 generations and
/// the broken one writes one per hook.
#[test]
fn concurrent_post_tool_use_coalesces_to_one_build() {
    let root = Arc::new(scratch("coalesce"));
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(root.as_path())
        .status()
        .unwrap()
        .success());
    let before = generation_id(root.as_path()).expect("a built store reports a generation");
    std::fs::write(root.join("a.py"), "def a():\n    return 2\n").unwrap();

    let payload = serde_json::to_string(&json!({ "cwd": root.to_string_lossy() })).unwrap();
    let payload = Arc::new(payload);
    let mut handles = Vec::new();
    for _ in 0..20 {
        let payload = Arc::clone(&payload);
        handles.push(thread::spawn(move || {
            run_hook("post-tool-use", payload.as_bytes(), &[])
        }));
    }
    for handle in handles {
        let run = handle.join().unwrap();
        assert_eq!(run.code, Some(0), "{}", run.stderr);
    }

    let after = wait_for_quiescence(root.as_path());
    let builds = after.saturating_sub(before);
    eprintln!("coalescing: {builds} generation(s) from a 20-hook burst");

    assert!(
        builds >= 1,
        "the burst produced no build at all, so this test would pass against a \
         hook that does nothing"
    );
    assert!(
        builds <= 6,
        "{builds} builds from a 20-hook burst: the lock is not coalescing them"
    );

    assert!(
        !build_lock_is_held(root.as_path()),
        "the build lock outlived every child that could remove it"
    );
    let _ = std::fs::remove_dir_all(root.as_path());
}

#[test]
fn unsafe_home_without_store_is_skipped() {
    let home = std::env::var("HOME").unwrap_or_default();
    if home.is_empty() {
        return;
    }
    let payload = json!({ "cwd": home });
    let run = run_hook(
        "post-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stderr.contains("no-op") || run.stderr.contains("no indexed"),
        "home without a store must be skipped, not indexed: {}",
        run.stderr
    );
}

/// Make a store-bearing root's lock directory unwritable.
///
/// `detach_build` creates `codeintel/hook-build.running`, so a read-only
/// `codeintel` turns "this root was acted on" into a non-zero exit. That is the
/// only externally visible difference between acting on a root and skipping it,
/// and this file already relies on it for the sibling-union regression.
fn make_undetachable(root: &Path) {
    let codeintel = root.join(".devcouncil/codeintel");
    #[cfg(windows)]
    {
        // Windows ignores the read-only attribute on a directory, so the hook
        // still created its lock there and this helper disabled nothing. A
        // deny ACE for Everyone (S-1-1-0) on writing is what refuses the
        // lock's `mkdir`, administrators included.
        icacls(&codeintel, &["/deny", "*S-1-1-0:(W)"]);
    }
    #[cfg(not(windows))]
    {
        let mut perms = std::fs::metadata(&codeintel).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&codeintel, perms).unwrap();
    }
}

fn make_detachable(root: &Path) {
    let codeintel = root.join(".devcouncil/codeintel");
    #[cfg(windows)]
    icacls(&codeintel, &["/remove:d", "*S-1-1-0"]);
    #[cfg(not(windows))]
    {
        let mut perms = std::fs::metadata(&codeintel).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&codeintel, perms).unwrap();
    }
}

#[cfg(windows)]
fn icacls(path: &Path, args: &[&str]) {
    let out = Command::new("icacls")
        .arg(path)
        .args(args)
        .output()
        .expect("icacls runs");
    assert!(
        out.status.success(),
        "icacls {args:?} failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// `--root` must pin the repository, and the payload must not move it.
///
/// This asserted only that the hook exited 0, which a hook that honours the pin
/// and a hook that quietly indexes the payload's repository satisfy equally —
/// and so would a hook that did nothing at all. Both directions are checked
/// here instead, each by the root that fails when it is the one acted on.
#[test]
fn pinned_root_disables_discovery() {
    let pinned = scratch("pin");
    seed_store(&pinned);
    let other = scratch("pin-other");
    seed_store(&other);
    let payload = serde_json::to_string(&json!({
        "cwd": other.to_string_lossy(),
        "workspace_roots": [other.to_string_lossy()],
    }))
    .unwrap();

    // The payload's repository is the one that cannot be built. Discovery would
    // pick it and fail; honouring the pin never touches it.
    make_undetachable(&other);
    let run = run_hook(
        "post-tool-use",
        payload.as_bytes(),
        &["--root", pinned.to_str().unwrap()],
    );
    assert_eq!(
        run.code,
        Some(0),
        "the payload's repository was indexed despite the pin: {}",
        run.stderr
    );
    make_detachable(&other);

    // Inverted: now the PINNED repository is the one that cannot be built, so a
    // non-zero exit is positive evidence the pin — not the payload — was acted
    // on. Without this half, a hook that selected nothing would still pass.
    //
    // A FRESH pinned root, because the first half already took and released a
    // build lock under the old one. A hook that finds a lock still standing
    // returns `Ok(false)` and exits 0 — which would read here as "the pin was
    // ignored" when it actually means "the pin was honoured twice".
    let pinned = scratch("pin-locked");
    seed_store(&pinned);
    make_undetachable(&pinned);
    #[cfg(unix)]
    if !restriction_holds(pinned.join(".devcouncil/codeintel")) {
        make_detachable(&pinned);
        return;
    }
    let run = run_hook(
        "post-tool-use",
        payload.as_bytes(),
        &["--root", pinned.to_str().unwrap()],
    );
    assert_ne!(
        run.code,
        Some(0),
        "the pinned repository was never acted on, so the pin proves nothing"
    );
    assert!(
        names(&run.stderr, &pinned),
        "the failure must name the pinned root, not another repository: {}",
        run.stderr
    );
    make_detachable(&pinned);

    let _ = std::fs::remove_dir_all(&pinned);
    let _ = std::fs::remove_dir_all(&other);
}

/// Cursor native sessionStart is fire-and-forget JSON. Plaintext briefing is
/// logged as "Failed to parse hook stdout as JSON" and never reaches the agent.
///
/// The live Cursor 3.20 payload has `cursor_version` + `workspace_roots` and
/// no `cwd`. The unwrap in `run_hook_command` that pastes Claude's
/// `additionalContext` as raw text is the defect this names.
#[test]
fn cursor_session_start_stdout_is_json_additional_context() {
    let root = scratch("cursor-start");
    seed_store(&root);
    let payload = json!({
        "conversation_id": "conv-cursor-1",
        "generation_id": "gen-1",
        "session_id": "conv-cursor-1",
        "hook_event_name": "sessionStart",
        "cursor_version": "3.20.7",
        "composer_mode": "agent",
        "workspace_roots": [root.to_string_lossy()],
    });
    let run = run_hook(
        "session-start",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let value: serde_json::Value = serde_json::from_str(run.stdout.trim()).unwrap_or_else(|err| {
        panic!(
            "Cursor sessionStart stdout must be JSON, not plaintext ({err}):\n{}",
            run.stdout
        )
    });
    let ctx = value["additional_context"]
        .as_str()
        .unwrap_or_else(|| panic!("missing additional_context: {value}"));
    assert!(
        ctx.contains("Ask DevMap") || ctx.contains("devmap_search"),
        "the briefing the agent reads is missing: {ctx}"
    );
    assert!(
        value.get("permission").is_none(),
        "sessionStart must not emit a permission decision: {value}"
    );
    assert!(
        value.get("hookSpecificOutput").is_none(),
        "Cursor native schema is snake_case additional_context, not Claude nested JSON: {value}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Claude pastes exit-0 stdout into the model. A JSON blob there is the
/// briefing the agent never reads as prose.
#[test]
fn claude_session_start_stdout_is_plaintext_briefing() {
    let root = scratch("claude-start");
    seed_store(&root);
    let payload = json!({
        "session_id": "claude-1",
        "hook_event_name": "SessionStart",
        "cwd": root.to_string_lossy(),
        "source": "startup",
    });
    let run = run_hook(
        "session-start",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let text = run.stdout.trim();
    assert!(
        !text.starts_with('{'),
        "Claude SessionStart must stay plaintext, got {text}"
    );
    assert!(
        text.contains("Ask DevMap") || text.contains("devmap_search"),
        "Claude must still receive the briefing: {text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Quotes, newlines, and non-ASCII in the briefing must still be a document
/// Cursor's parser accepts. A hand-built string would break on the first
/// repository whose status line contained a quote.
#[test]
fn cursor_session_start_stdout_survives_hostile_briefing_characters() {
    let root = scratch("cursor-quotes");
    seed_store(&root);
    // The repository *name* is interpolated into the briefing.
    // `"` cannot appear in a Windows file name, so no Windows repository can
    // carry it; there the name keeps every other character that is hostile to
    // a hand-built JSON string. Creating it failed with os error 123.
    #[cfg(not(windows))]
    let named = root.join("repo \"quotes\" and 日本語");
    #[cfg(windows)]
    let named = root.join("repo 'quotes' {braces} and 日本語");
    std::fs::create_dir_all(&named).unwrap();
    seed_store(&named);
    let payload = json!({
        "cursor_version": "3.20.7",
        "hook_event_name": "sessionStart",
        "session_id": "s-quotes",
        "workspace_roots": [named.to_string_lossy()],
    });
    let run = run_hook(
        "session-start",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let value: serde_json::Value =
        serde_json::from_str(run.stdout.trim()).expect("hostile briefing must still be JSON");
    let ctx = value["additional_context"].as_str().expect("context");
    assert!(!ctx.is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// Cursor `preToolUse` is a permission hook: invalid JSON or a schema mismatch
/// **blocks the tool**. Dev Map must never sit there, and if a user wires the
/// binary there anyway, stdout must be empty so the call fails open.
#[test]
fn cursor_pre_tool_use_on_a_permission_event_emits_no_stdout() {
    let root = scratch("cursor-perm");
    seed_queryable(&root);
    let payload = json!({
        "cursor_version": "3.20.7",
        "hook_event_name": "preToolUse",
        "session_id": "perm-1",
        "workspace_roots": [root.to_string_lossy()],
        "tool_name": "Read",
        "tool_input": {"file_path": root.join("a.rs").to_string_lossy()},
    });
    let run = run_hook(
        "pre-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.trim().is_empty(),
        "permission-hook stdout must be empty (fail open), got {:?}",
        run.stdout
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The first-nav nudge on Cursor is `postToolUse` (additional_context is
/// documented there). Matcher `Read|Grep` is what the installer emits; this
/// is the binary contract that handler must satisfy: a `Read` of an indexed
/// file answers with that file's signature list, and a `Grep`, which names no
/// file, with the directive.
///
/// The header names the repository's directory, so a check for `devmap`
/// anywhere in the text passes or fails with the scratch path, not the answer.
#[test]
fn cursor_post_tool_use_navigation_emits_additional_context_json() {
    for (tool, tool_input, wanted) in [
        ("Read", None, "a.py::a (Function)"),
        (
            "Grep",
            Some(json!({"pattern": "def a"})),
            "Ask DevMap before reading files or grepping: run `devmap impact <name>",
        ),
    ] {
        let root = scratch("cursor-post-nav");
        seed_queryable(&root);
        let tool_input =
            tool_input.unwrap_or_else(|| json!({"file_path": root.join("a.py").to_string_lossy()}));
        let payload = json!({
            "cursor_version": "3.20.7",
            "hook_event_name": "postToolUse",
            "session_id": "post-nav-1",
            "workspace_roots": [root.to_string_lossy()],
            "tool_name": tool,
            "tool_input": tool_input,
        });
        let run = run_hook(
            "pre-tool-use",
            serde_json::to_string(&payload).unwrap().as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "{tool}: {}", run.stderr);
        let value: serde_json::Value =
            serde_json::from_str(run.stdout.trim()).unwrap_or_else(|err| {
                panic!(
                    "{tool}: Cursor postToolUse stdout must be JSON ({err}):\n{}",
                    run.stdout
                )
            });
        let ctx = value["additional_context"]
            .as_str()
            .unwrap_or_else(|| panic!("{tool}: missing additional_context: {value}"));
        assert!(
            ctx.contains(wanted),
            "{tool}: want `{wanted}` in the first-nav context: {ctx}"
        );
        assert!(value.get("permission").is_none(), "{value}");
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// `--json` is the debug/CI shape: Claude nested document, even when stdin
/// looks like Cursor. Hosts never pass `--json`.
#[test]
fn json_flag_keeps_claude_nested_shape_for_a_cursor_payload() {
    let root = scratch("cursor-json-flag");
    seed_store(&root);
    let payload = json!({
        "cursor_version": "3.20.7",
        "hook_event_name": "sessionStart",
        "workspace_roots": [root.to_string_lossy()],
    });
    let run = run_hook(
        "session-start",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &["--json"],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let value: serde_json::Value = serde_json::from_str(run.stdout.trim()).expect("JSON flag");
    assert!(
        value
            .pointer("/hookSpecificOutput/additionalContext")
            .is_some(),
        " --json must keep the internal Claude document: {value}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A Cursor payload naming more roots than the cap still has to be a document
/// the host can parse, not a panic or a truncated fragment.
#[test]
fn cursor_session_start_caps_workspace_roots_and_stays_json() {
    let base = scratch("cursor-cap");
    let mut roots = Vec::new();
    for i in 0..10 {
        let root = base.join(format!("r{i}"));
        seed_store(&root);
        roots.push(root.to_string_lossy().into_owned());
    }
    let payload = json!({
        "cursor_version": "3.20.7",
        "hook_event_name": "sessionStart",
        "session_id": "cap-1",
        "workspace_roots": roots,
    });
    let run = run_hook(
        "session-start",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let value: serde_json::Value =
        serde_json::from_str(run.stdout.trim()).expect("capped sessionStart must still be JSON");
    assert!(value["additional_context"].as_str().is_some());
    let _ = std::fs::remove_dir_all(&base);
}

/// Every Cursor permission event name must fail open at the process boundary,
/// not only in the unit that wraps stdout. One queryable store, because
/// PreToolUse stays silent when the index cannot answer — that silence is
/// not the fail-open this names.
#[test]
fn cursor_permission_events_emit_no_stdout() {
    let root = scratch("cursor-perm-all");
    seed_queryable(&root);
    for event_name in [
        "preToolUse",
        "beforeReadFile",
        "beforeShellExecution",
        "beforeMCPExecution",
        "beforeTabFileRead",
        "subagentStart",
    ] {
        let payload = json!({
            "cursor_version": "3.20.7",
            "hook_event_name": event_name,
            "session_id": format!("perm-{event_name}"),
            "workspace_roots": [root.to_string_lossy()],
            "tool_name": "Read",
            "tool_input": {"file_path": root.join("a.py").to_string_lossy()},
        });
        let run = run_hook(
            "pre-tool-use",
            serde_json::to_string(&payload).unwrap().as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "{event_name}: {}", run.stderr);
        assert!(
            run.stdout.trim().is_empty(),
            "{event_name} must fail open, got {:?}",
            run.stdout
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Concurrent Cursor sessionStarts must each be one JSON document, not a
/// torn or interleaved write.
#[test]
fn concurrent_cursor_session_start_stdout_is_each_one_json_document() {
    let root = Arc::new(scratch("cursor-fanout"));
    seed_store(root.as_path());
    let payload = serde_json::to_string(&json!({
        "cursor_version": "3.20.7",
        "hook_event_name": "sessionStart",
        "workspace_roots": [root.to_string_lossy()],
    }))
    .unwrap();
    let payload = Arc::new(payload);
    let mut handles = Vec::new();
    for i in 0..8 {
        let payload = Arc::clone(&payload);
        handles.push(thread::spawn(move || {
            let run = run_hook("session-start", payload.as_bytes(), &[]);
            (i, run)
        }));
    }
    for handle in handles {
        let (i, run) = handle.join().unwrap();
        assert_eq!(run.code, Some(0), "hook {i}: {}", run.stderr);
        let value: serde_json::Value =
            serde_json::from_str(run.stdout.trim()).unwrap_or_else(|err| {
                panic!(
                    "hook {i} stdout must be one JSON document ({err}): {:?}",
                    run.stdout
                )
            });
        assert!(
            value["additional_context"].as_str().is_some(),
            "hook {i}: {value}"
        );
        assert!(value.get("permission").is_none(), "hook {i}: {value}");
    }
    let _ = std::fs::remove_dir_all(root.as_path());
}

// ---- pre-tool-use under load -------------------------------------------
//
// The properties below were first established with throwaway shell scripts
// driving the release binary. That proved them once, on one machine, and then
// the evidence was deleted. They belong here, against `DEVMAP`, where a
// regression fails the build instead of going unnoticed.

/// Where a repository keeps its per-session hook markers.
///
/// Resolved, never assumed: a repository built by `devmap build` may use either
/// layout, and a test that hard-codes `.devcouncil` looks in an empty directory
/// and reports "0 markers" as a pass. That exact mistake made the first version
/// of this check pass while proving nothing.
fn hook_marker_dir(root: &Path) -> PathBuf {
    let state = if root.join(".devmap").is_dir() {
        root.join(".devmap")
    } else {
        root.join(".devcouncil")
    };
    state.join("codeintel").join("hooks")
}

fn claude_nav_payload(root: &Path, session: &str) -> String {
    serde_json::to_string(&json!({
        "session_id": session,
        "cwd": root.to_string_lossy(),
        "hook_event_name": "PreToolUse",
        "tool_name": "Read",
        "tool_input": {"file_path": root.join("a.py").to_string_lossy()},
    }))
    .unwrap()
}

/// A parallel fan-out of first reads must produce one directive, not N.
///
/// The claim is a single `create_new`, which is atomic, so exactly one member of
/// the burst wins. This is the test that catches a future rewrite to
/// read-then-write: that races, and under load would paste the directive into
/// the session several times over.
#[test]
fn pre_tool_use_first_navigation_emits_exactly_once_under_concurrency() {
    let root = Arc::new(scratch("pretool-burst"));
    seed_queryable(root.as_path());
    let payload = Arc::new(claude_nav_payload(root.as_path(), "burst-session"));

    let mut handles = Vec::new();
    for _ in 0..32 {
        let payload = Arc::clone(&payload);
        handles.push(thread::spawn(move || {
            run_hook("pre-tool-use", payload.as_bytes(), &[])
        }));
    }
    let mut spoke = 0;
    for handle in handles {
        let run = handle.join().unwrap();
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        if !run.stdout.trim().is_empty() {
            spoke += 1;
        }
    }
    assert_eq!(
        spoke, 1,
        "a 32-way burst emitted the session's directive {spoke} times"
    );
    let _ = std::fs::remove_dir_all(root.as_path());
}

/// Markers are bounded, and the check that says so actually ran.
///
/// Asserting only `<= cap` passes when nothing was written at all, which is the
/// same answer a broken hook gives. Both bounds are required.
#[test]
fn pre_tool_use_markers_stay_bounded_across_many_sessions() {
    let root = scratch("pretool-bound");
    seed_queryable(&root);
    let markers = hook_marker_dir(&root);
    let _ = std::fs::remove_dir_all(&markers);

    for session in 0..150 {
        let run = run_hook(
            "pre-tool-use",
            claude_nav_payload(&root, &format!("sess-{session}")).as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "session {session}: {}", run.stderr);
    }

    let count = std::fs::read_dir(&markers)
        .map(|entries| entries.flatten().count())
        .unwrap_or(0);
    assert!(
        count > 0,
        "no marker was written at all, so this check proved nothing about the bound"
    );
    assert!(
        count <= devmap_cli_max_markers(),
        "{count} markers survived 150 sessions; the cap is {}",
        devmap_cli_max_markers()
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The cap the hook enforces. Kept beside the test that asserts it rather than
/// imported: this suite drives the binary as a subprocess and has no access to
/// the crate's internals, so the number is part of the observable contract.
fn devmap_cli_max_markers() -> usize {
    64
}

/// Exit 2 blocks the agent's tool call. Nothing this hook can be fed may reach
/// it — not malformed input, not a hostile session id, not stdin past the 1 MiB
/// bound.
#[test]
fn pre_tool_use_never_blocks_a_tool_call() {
    let root = scratch("pretool-hostile");
    seed_queryable(&root);

    let oversized = {
        let mut payload = String::from("{\"tool_name\":\"Read\",\"pad\":\"");
        payload.push_str(&"x".repeat(1024 * 1024 + 4096));
        payload.push_str("\"}");
        payload
    };

    let cases: Vec<(&str, String)> = vec![
        ("empty", String::new()),
        ("truncated json", "{".into()),
        ("json null", "null".into()),
        ("json array", "[]".into()),
        ("null tool name", json!({"tool_name": null}).to_string()),
        (
            "path-escaping session id",
            json!({
                "session_id": "../../etc/passwd",
                "cwd": root.to_string_lossy(),
                "tool_name": "Read",
            })
            .to_string(),
        ),
        (
            "nonexistent cwd",
            json!({"tool_name": "Read", "cwd": "/nonexistent/devmap/probe"}).to_string(),
        ),
        (
            "shell search verb",
            json!({
                "session_id": "shell-1",
                "cwd": root.to_string_lossy(),
                "tool_name": "Bash",
                "tool_input": {"command": "rg TODO src/"},
            })
            .to_string(),
        ),
        ("oversized stdin", oversized),
    ];

    for (label, payload) in cases {
        let run = run_hook("pre-tool-use", payload.as_bytes(), &[]);
        assert_ne!(
            run.code,
            Some(2),
            "{label}: exit 2 blocks the tool call; stderr: {}",
            run.stderr
        );
        assert_eq!(
            run.code,
            Some(0),
            "{label}: expected a clean no-op; stderr: {}",
            run.stderr
        );
    }

    // Every case above takes a no-op path, so none of them reach the error
    // branch — which is how a mutation turning that branch's exit code into 2
    // survived this test. `--root` at a path that does not exist is the one
    // input that makes root selection genuinely fail, so this is the case that
    // proves a *failure* still refuses to block.
    let failing = run_hook(
        "pre-tool-use",
        claude_nav_payload(&root, "forced-failure").as_bytes(),
        &["--root", "/nonexistent/devmap/pinned"],
    );
    assert_ne!(
        failing.code,
        Some(2),
        "a hook failure must never exit 2: it would block the tool call. stderr: {}",
        failing.stderr
    );
    assert_eq!(
        failing.code,
        Some(1),
        "a genuine failure is exit 1; stderr: {}",
        failing.stderr
    );
    assert!(
        failing.stdout.trim().is_empty(),
        "a failed hook must emit nothing, got {:?}",
        failing.stdout
    );

    // A hostile session id must not have escaped the marker directory.
    let markers = hook_marker_dir(&root);
    if let Ok(entries) = std::fs::read_dir(&markers) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.contains("..") && !name.contains('/'),
                "marker name escaped its directory: {name}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A tool that is not navigation must cost nothing and say nothing.
///
/// The root here is real and queryable **on purpose**. An earlier version of
/// this test pointed at a nonexistent directory, reasoning that a silent no-op
/// proved the short circuit had run first — but a payload naming no indexed
/// repository is silent anyway, so deleting the short circuit left the test
/// green. Against a root the hook *would* happily advertise, silence can only
/// mean the tool name was rejected before any of that.
#[test]
fn pre_tool_use_skips_non_navigation_tools() {
    let root = scratch("pretool-skip");
    seed_queryable(&root);

    // Control: this root does speak, so the assertions below mean something.
    let control = run_hook(
        "pre-tool-use",
        claude_nav_payload(&root, "skip-control").as_bytes(),
        &[],
    );
    assert_eq!(control.code, Some(0), "{}", control.stderr);
    assert!(
        !control.stdout.trim().is_empty(),
        "the control read must emit, or this test cannot detect a regression"
    );

    for tool in ["Write", "Edit", "NotebookEdit", "WebFetch", "TodoWrite"] {
        let payload = json!({
            "session_id": format!("skip-{tool}"),
            "cwd": root.to_string_lossy(),
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
        });
        let run = run_hook(
            "pre-tool-use",
            serde_json::to_string(&payload).unwrap().as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "{tool}: {}", run.stderr);
        assert!(
            run.stdout.trim().is_empty(),
            "{tool} produced stdout: {:?}",
            run.stdout
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Two sessions are two directives; the marker is scoped, not global.
#[test]
fn pre_tool_use_speaks_once_for_each_distinct_session() {
    let root = scratch("pretool-two-sessions");
    seed_queryable(&root);

    let mut spoke = 0;
    for session in ["alpha", "beta"] {
        for attempt in 0..2 {
            let run = run_hook(
                "pre-tool-use",
                claude_nav_payload(&root, session).as_bytes(),
                &[],
            );
            assert_eq!(run.code, Some(0), "{session}/{attempt}: {}", run.stderr);
            if !run.stdout.trim().is_empty() {
                spoke += 1;
            }
        }
    }
    assert_eq!(
        spoke, 2,
        "two sessions reading twice each must yield exactly two directives"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// An index that is queryable but holds nothing must produce silence.
///
/// The store here is **built**, not a stub: this repository indexes cleanly to
/// `query_ready: true, node_count: 0`, and would answer every question
/// "absent" — the single most expensive wrong answer it can give. An earlier
/// version seeded a fake sqlite file instead, so the probe failed outright and
/// the emptiness guard was never the thing under test; deleting that guard left
/// it green.
///
/// The fixture is a `.txt` file specifically. A `README.md` does *not* work:
/// markdown headings are indexed, so it yields one symbol and the hook
/// correctly advertises it — measured, after that fixture failed this test.
#[test]
fn pre_tool_use_is_silent_when_the_index_is_empty() {
    let root = scratch("pretool-empty-index");
    std::fs::write(root.join("notes.txt"), "prose, no code and no headings\n").unwrap();
    let build = Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "building an empty repository must still succeed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let run = run_hook(
        "pre-tool-use",
        claude_nav_payload(&root, "empty-1").as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.trim().is_empty(),
        "an index holding no symbols must not be advertised, got {:?}",
        run.stdout
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A store file that is not a usable index must also stay silent.
#[test]
fn pre_tool_use_is_silent_when_the_store_cannot_be_read() {
    let root = scratch("pretool-unreadable");
    seed_store(&root);
    let run = run_hook(
        "pre-tool-use",
        claude_nav_payload(&root, "unreadable-1").as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.trim().is_empty(),
        "an unreadable store must not be advertised, got {:?}",
        run.stdout
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Run one git command in `dir` with the ambient environment neutralised.
fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A linked worktree must not be briefed with its parent checkout's index.
///
/// The layout is the one agents actually get: the worktree lives *inside* the
/// checkout it was made from, at `.claude/worktrees/<lane>`, so an upward walk
/// for a store reaches the parent's. That store describes a different commit,
/// and the lane's own `status` answers `query_ready:false` — so a brief saying
/// "ready, N symbols" is a check that could not run reporting what a check
/// that ran and passed reports. The CLI is already held to this by
/// `a_new_linked_worktree_is_truthfully_missing_until_bootstrapped_locally`;
/// the hook is the surface every agent actually reads.
///
/// The parent leg is a positive control: without it, a hook that had gone
/// silent for every repository would satisfy the negative assertions.
#[test]
fn a_nested_linked_worktree_is_not_briefed_with_the_parent_index() {
    let base = scratch("worktree-escape");
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();

    git(&main, &["init", "-q"]);
    std::fs::write(
        main.join("alpha.py"),
        "def alpha_only_in_main():\n    return 1\n",
    )
    .unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "fixture"]);

    let build = Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&main)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "parent build must succeed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    let brief = |cwd: &Path| -> String {
        let payload = json!({
            "session_id": "worktree-escape",
            "hook_event_name": "SessionStart",
            "cwd": cwd.to_string_lossy(),
            "source": "startup",
        });
        let run = run_hook(
            "session-start",
            serde_json::to_string(&payload).unwrap().as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        run.stdout
    };

    // Positive control: the parent really is indexed, and is briefed as ready.
    let parent_brief = brief(&main);
    assert!(
        parent_brief.contains("ready,"),
        "the indexed parent must still be briefed as ready, got {parent_brief:?}"
    );

    std::fs::create_dir_all(main.join(".claude/worktrees")).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".claude/worktrees/lane",
        ],
    );
    let lane = main.join(".claude/worktrees/lane");
    assert!(
        lane.join(".git").is_file(),
        "lane must be a linked worktree"
    );

    // Ground truth the brief has to agree with.
    let status = Command::new(DEVMAP)
        .args(["--json", "status"])
        .current_dir(&lane)
        .output()
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        status["query_ready"], false,
        "fixture invalid: the lane was already indexed"
    );

    let lane_brief = brief(&lane);
    assert!(
        !lane_brief.contains("ready,"),
        "an unindexed worktree was briefed as ready: {lane_brief:?}"
    );
    assert!(
        !lane_brief.contains("main:"),
        "the brief named the enclosing checkout: {lane_brief:?}"
    );

    // The bound must withhold the *parent's* index, not disable discovery:
    // once the lane is built, its own index is what the brief reports. Without
    // this leg, making the hook permanently silent inside every worktree would
    // pass every assertion above.
    let build_lane = Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&lane)
        .output()
        .unwrap();
    assert!(
        build_lane.status.success(),
        "lane build must succeed: {}",
        String::from_utf8_lossy(&build_lane.stderr)
    );
    let built = brief(&lane);
    assert!(
        built.contains("lane: ready,"),
        "a locally built worktree must be briefed with its own index: {built:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// The walk stops at the nearest gitlink, at any depth, and fails closed.
///
/// Two ways the bound could be wrong in opposite directions: a nested
/// subdirectory of the worktree could escape by being examined before the
/// boundary is recognised, and a directory carrying a `.git` file that is not
/// a worktree at all (a submodule, or a stray gitlink) could be walked past.
/// Both must stop, because in both cases the enclosing store describes code
/// this directory does not contain. Being wrong in the closed direction costs
/// a "run devmap build"; being wrong in the open direction is a false "ready".
#[test]
fn the_store_walk_stops_at_the_nearest_gitlink_however_deep() {
    let base = scratch("gitlink-bound");
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();

    git(&main, &["init", "-q"]);
    std::fs::write(main.join("alpha.py"), "def alpha():\n    return 1\n").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "fixture"]);
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&main)
        .output()
        .unwrap()
        .status
        .success());

    let brief_of = |cwd: &Path| -> String {
        let payload = json!({
            "session_id": "gitlink-bound",
            "hook_event_name": "SessionStart",
            "cwd": cwd.to_string_lossy(),
            "source": "startup",
        });
        let run = run_hook(
            "session-start",
            serde_json::to_string(&payload).unwrap().as_bytes(),
            &[],
        );
        assert_eq!(run.code, Some(0), "{}", run.stderr);
        run.stdout
    };

    // A subdirectory of the *main* checkout still reaches the root store:
    // there is no boundary between them, and bounding that would be a
    // regression, not a fix.
    let inner = main.join("pkg/deep");
    std::fs::create_dir_all(&inner).unwrap();
    assert!(
        brief_of(&inner).contains("ready,"),
        "a plain subdirectory must still find its own repository's store"
    );

    // Several levels below a linked worktree, the boundary still holds.
    std::fs::create_dir_all(main.join(".claude/worktrees")).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".claude/worktrees/lane",
        ],
    );
    let deep = main.join(".claude/worktrees/lane/a/b/c");
    std::fs::create_dir_all(&deep).unwrap();
    let deep_brief = brief_of(&deep);
    assert!(
        !deep_brief.contains("ready,"),
        "depth defeated the worktree boundary: {deep_brief:?}"
    );

    // A bare gitlink that is not a registered worktree — a submodule, or a
    // leftover file. `.git` existing is the boundary; its validity is git's
    // business, and treating an unreadable one as "no boundary" is the open
    // direction.
    let sub = main.join("vendor/sub");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join(".git"), "gitdir: ../../.git/modules/sub\n").unwrap();
    let sub_brief = brief_of(&sub);
    assert!(
        !sub_brief.contains("ready,"),
        "a gitlinked subdirectory inherited the superproject's index: {sub_brief:?}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Under concurrency, across many worktrees, the brief agrees with `status`.
///
/// This is the invariant the bound exists to protect, stated as a property
/// instead of a case: for every working tree, what the SessionStart brief says
/// about readiness must match what that tree's own `devmap status` says. The
/// escape was exactly a disagreement between those two answers, so asserting
/// agreement catches the whole class rather than the one layout that exposed
/// it — including any future tier that resolves roots differently.
///
/// Lanes alternate built and bare so both verdicts are exercised, each built
/// lane carries a different number of symbols so a brief carrying another
/// tree's counts is visible rather than merely plausible, and every lane is
/// briefed from several threads at once because the hook coalesces work
/// through lock directories keyed on the resolved root — a root resolved to
/// the parent would collide there too.
#[test]
fn briefs_agree_with_status_across_many_worktrees_under_concurrency() {
    const LANES: usize = 6;
    const THREADS_PER_LANE: usize = 3;

    let base = scratch("worktree-storm");
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();

    git(&main, &["init", "-q"]);
    std::fs::write(main.join("alpha.py"), "def alpha():\n    return 1\n").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "fixture"]);
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&main)
        .output()
        .unwrap()
        .status
        .success());

    let main_status: serde_json::Value = serde_json::from_slice(
        &Command::new(DEVMAP)
            .args(["--json", "status"])
            .current_dir(&main)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let main_nodes = main_status["node_count"].as_u64().unwrap();

    std::fs::create_dir_all(main.join(".claude/worktrees")).unwrap();
    let mut lanes = Vec::new();
    for n in 0..LANES {
        let rel = format!(".claude/worktrees/lane{n}");
        git(&main, &["worktree", "add", "-q", "--detach", &rel]);
        let lane = main.join(&rel);
        let built = n % 2 == 0;
        // A distinct symbol count per lane, built or not: a brief that quoted
        // a different tree's index would name a number that is not this
        // lane's. Bare lanes need it too, because SessionStart starts a
        // background build in a worktree of an indexed repository, so a later
        // thread in the storm may find a bare lane indexed — by its own build,
        // which must not count like the main checkout's.
        let mut body = String::new();
        for f in 0..=n {
            body.push_str(&format!("def lane{n}_fn{f}():\n    return {f}\n"));
        }
        std::fs::write(lane.join("lane.py"), body).unwrap();
        if built {
            assert!(Command::new(DEVMAP)
                .args(["--json", "build", "."])
                .current_dir(&lane)
                .output()
                .unwrap()
                .status
                .success());
        }
        lanes.push((lane, built));
    }

    // Ground truth, read once per lane before the storm.
    let mut truth = Vec::new();
    for (lane, built) in &lanes {
        let out = Command::new(DEVMAP)
            .args(["--json", "status"])
            .current_dir(lane)
            .output()
            .unwrap();
        let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        let ready = status["query_ready"].as_bool().unwrap();
        assert_eq!(
            ready,
            *built,
            "fixture invalid for {}: query_ready={ready}, expected {built}",
            lane.display()
        );
        let nodes = status["node_count"].as_u64().unwrap();
        truth.push((lane.clone(), ready, nodes));
    }

    let truth = Arc::new(truth);
    let mut handles = Vec::new();
    for slot in 0..truth.len() {
        for attempt in 0..THREADS_PER_LANE {
            let truth = Arc::clone(&truth);
            handles.push(thread::spawn(move || {
                let (lane, ready, nodes) = &truth[slot];
                let payload = json!({
                    "session_id": format!("storm-{slot}-{attempt}"),
                    "hook_event_name": "SessionStart",
                    "cwd": lane.to_string_lossy(),
                    "source": "startup",
                });
                let run = run_hook(
                    "session-start",
                    serde_json::to_string(&payload).unwrap().as_bytes(),
                    &[],
                );
                assert_eq!(run.code, Some(0), "{}", run.stderr);
                let text = run.stdout;
                if *ready {
                    let expected = format!("{nodes} symbols");
                    assert!(
                        text.contains(&expected),
                        "{} was briefed with counts that are not its own: wanted {expected:?}, got {text:?}",
                        lane.display()
                    );
                } else if text.contains("ready,") {
                    // Indexed mid-storm by the background build an earlier
                    // brief of this same lane started. Its counts are its own
                    // only if they are not the main checkout's.
                    assert!(
                        !text.contains(&format!("{main_nodes} symbols")),
                        "{} was briefed as ready with the main checkout's counts: {text:?}",
                        lane.display()
                    );
                } else {
                    // Before the background build, or while it runs: the store
                    // either does not exist yet or holds no generation.
                    assert!(
                        text.contains("no DevMap index in this working tree")
                            || text.contains("NOT QUERYABLE"),
                        "{} is not indexed and was not told so: {text:?}",
                        lane.display()
                    );
                }
                assert!(
                    !text.contains("main:"),
                    "{} was briefed with the enclosing checkout: {text:?}",
                    lane.display()
                );
            }));
        }
    }
    for handle in handles {
        handle.join().expect("a concurrent brief panicked");
    }

    let _ = std::fs::remove_dir_all(&base);
}

/// An unindexed working tree is told so, and told how to fix it — on
/// SessionStart, and nowhere else.
///
/// Withholding the parent's index leaves a second failure behind if the hook
/// simply goes quiet: the agent cannot distinguish "DevMap has nothing to
/// say" from "DevMap is not here", and reads an empty `devmap_search` as
/// proof of absence. So the brief names the tree, names `devmap build`, and
/// carries the caveat.
///
/// The PreToolUse leg is the fence, not a nicety. That event decides an
/// authorization outcome; its handler is contracted to stay silent when the
/// index cannot answer, and `devmap integrate` refuses to install onto it at
/// all. Emitting the notice there would be a code index volunteering context
/// into a permission decision. This asserts the emitted document is empty.
#[test]
fn an_unindexed_worktree_is_told_how_to_index_itself_on_session_start_only() {
    let base = scratch("unindexed-notice");
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();

    git(&main, &["init", "-q"]);
    std::fs::write(main.join("alpha.py"), "def alpha():\n    return 1\n").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "fixture"]);
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&main)
        .output()
        .unwrap()
        .status
        .success());

    std::fs::create_dir_all(main.join(".claude/worktrees")).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".claude/worktrees/lane",
        ],
    );
    let lane = main.join(".claude/worktrees/lane");

    // PreToolUse first: SessionStart now starts this lane's own build (the
    // main checkout is indexed), and the authorization leg is about a tree
    // that has none.
    let pre = run_hook(
        "pre-tool-use",
        serde_json::to_string(&json!({
            "session_id": "unindexed-notice",
            "hook_event_name": "PreToolUse",
            "cwd": lane.to_string_lossy(),
            "tool_name": "Read",
            "tool_input": {"file_path": lane.join("alpha.py").to_string_lossy()},
        }))
        .unwrap()
        .as_bytes(),
        &[],
    );
    assert_eq!(pre.code, Some(0), "{}", pre.stderr);
    assert!(
        pre.stdout.trim().is_empty(),
        "PreToolUse must emit nothing for an unindexed tree, got {:?}",
        pre.stdout
    );

    let start = run_hook(
        "session-start",
        serde_json::to_string(&json!({
            "session_id": "unindexed-notice",
            "hook_event_name": "SessionStart",
            "cwd": lane.to_string_lossy(),
            "source": "startup",
        }))
        .unwrap()
        .as_bytes(),
        &[],
    );
    assert_eq!(start.code, Some(0), "{}", start.stderr);
    assert!(
        start
            .stdout
            .contains("no DevMap index in this working tree"),
        "an unindexed worktree must say so: {:?}",
        start.stdout
    );
    assert!(
        start.stdout.contains("devmap build"),
        "the notice must name the remedy: {:?}",
        start.stdout
    );
    assert!(
        start.stdout.contains("lane"),
        "the notice must name the tree it is about: {:?}",
        start.stdout
    );
    assert!(
        !start.stdout.contains("ready,"),
        "the notice must not read as readiness: {:?}",
        start.stdout
    );

    // The main checkout is indexed, so this repository opted in: the hook
    // started the lane's own build rather than leaving the agent to skip it
    // and query the parent's index (ScholarLM, 2026-10-07).
    assert!(
        start.stdout.contains("started here in the background"),
        "an opted-in worktree's build must be started, not only named: {:?}",
        start.stdout
    );
    assert!(
        wait_until_queryable(&lane, Duration::from_secs(120)),
        "the background build never made the lane queryable"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Whether `root`'s own store answers `devmap status` as query-ready within
/// `limit`. Bounded: a build that never lands fails the test, it does not hang
/// it.
fn wait_until_queryable(root: &Path, limit: Duration) -> bool {
    let started = Instant::now();
    while started.elapsed() < limit {
        let status = Command::new(DEVMAP)
            .args(["--json", "status"])
            .current_dir(root)
            .output()
            .unwrap();
        let ready = serde_json::from_slice::<serde_json::Value>(&status.stdout)
            .ok()
            .and_then(|value| {
                value
                    .get("query_ready")
                    .and_then(serde_json::Value::as_bool)
            })
            .unwrap_or(false);
        let building = root
            .join(".devcouncil/codeintel/hook-build.running")
            .exists();
        if ready && !building {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    false
}

/// The control: a linked worktree whose main checkout has no store has not
/// opted in, so the hook keeps its rule that it never creates a store — it
/// names `devmap build` and starts nothing.
#[test]
fn an_unindexed_worktree_of_an_unindexed_repository_is_not_built() {
    let base = scratch("unindexed-optout");
    let main = base.join("main");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    std::fs::write(main.join("alpha.py"), "def alpha():\n    return 1\n").unwrap();
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "fixture"]);
    std::fs::create_dir_all(main.join(".claude/worktrees")).unwrap();
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            ".claude/worktrees/lane",
        ],
    );
    let lane = main.join(".claude/worktrees/lane");

    let start = run_hook(
        "session-start",
        serde_json::to_string(&json!({
            "session_id": "unindexed-optout",
            "hook_event_name": "SessionStart",
            "cwd": lane.to_string_lossy(),
            "source": "startup",
        }))
        .unwrap()
        .as_bytes(),
        &[],
    );
    assert_eq!(start.code, Some(0), "{}", start.stderr);
    assert!(
        start.stdout.contains("Run `devmap build` here"),
        "{:?}",
        start.stdout
    );
    assert!(
        !start.stdout.contains("background"),
        "nothing was started: {:?}",
        start.stdout
    );
    thread::sleep(Duration::from_millis(500));
    assert!(
        !lane.join(".devcouncil").exists() && !lane.join(".devmap").exists(),
        "a hook must not create a store in a repository that never opted in"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Thousands of symbols: the first-read hook cuts the list and says so.
#[test]
fn pre_tool_use_skeleton_cuts_a_huge_file_and_says_list_cut() {
    let root = scratch("skeleton-huge");
    let mut body = String::from("# huge\n");
    for i in 0..2500 {
        body.push_str(&format!("def f{i}():\n    return {i}\n"));
    }
    std::fs::write(root.join("huge.py"), &body).unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let payload = json!({
        "session_id": "skel-huge-1",
        "cwd": root.to_string_lossy(),
        "workspace_roots": [root.to_string_lossy()],
        "tool_name": "Read",
        "tool_input": {"file_path": root.join("huge.py").to_string_lossy()},
    });
    let run = run_hook(
        "pre-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_ne!(run.code, Some(2));
    assert!(
        run.stdout.contains("list cut:") || run.stdout.contains("definition"),
        "expected a skeleton paste with a cut, got {}",
        run.stdout
    );
    assert!(
        !run.stdout.contains("\"permission\""),
        "must not emit a permission decision: {}",
        run.stdout
    );
    let second = run_hook(
        "pre-tool-use",
        serde_json::to_string(&payload).unwrap().as_bytes(),
        &[],
    );
    assert_eq!(second.code, Some(0), "{}", second.stderr);
    assert!(
        second.stdout.trim().is_empty(),
        "second nav must stay silent: {}",
        second.stdout
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A notebook path the index does not hold is a distinct envelope.
#[test]
fn skeleton_cli_distinguishes_notebook_not_in_index() {
    let root = scratch("skeleton-nb");
    seed_queryable(&root);
    let out = Command::new(DEVMAP)
        .args(["--json", "skeleton", "analysis.ipynb"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(value["presence"], "not_in_index", "{value}");
    assert_eq!(value["shown"], 0);
    assert_eq!(value["total"], 0);
    assert_eq!(value["truncated"], false);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn skeleton_cli_empty_file_is_not_not_in_index() {
    let root = scratch("skeleton-empty");
    std::fs::write(root.join("empty.py"), "# just a comment\n").unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let out = Command::new(DEVMAP)
        .args(["--json", "skeleton", "empty.py"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(value["presence"], "not_in_index", "{value}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The lazy freshness walk's 30 ms default is a wall-clock budget: on a loaded
/// host it was cancelled and the clean skeleton carried an "index freshness
/// unverified" warning that has nothing to do with the parse. The skeleton
/// warnings under test are the parse's, so the walk gets a ceiling that only
/// bounds a hang.
const FRESHNESS_CEILING_MS: &str = "120000";

#[test]
fn skeleton_cli_warns_on_broken_file_and_omits_warning_on_clean_file() {
    let root = scratch("skeleton-incomplete");
    std::fs::write(root.join("clean.rs"), "pub fn good() -> i32 { 42 }\n").unwrap();
    std::fs::write(
        root.join("broken.rs"),
        "pub fn good() -> i32 { 1 }\npub fn broken( { {{{ let x = ;\n",
    )
    .unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());

    // Broken file: JSON must include walk_incomplete.
    let broken_json_out = Command::new(DEVMAP)
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", FRESHNESS_CEILING_MS)
        .args(["--json", "skeleton", "broken.rs"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        broken_json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&broken_json_out.stderr)
    );
    let broken_json: serde_json::Value = serde_json::from_slice(&broken_json_out.stdout).unwrap();
    let incomplete = broken_json["walk_incomplete"]
        .as_str()
        .expect("broken file JSON skeleton must include walk_incomplete");
    assert!(
        incomplete.contains("partial parse"),
        "expected partial parse reason, got: {broken_json}"
    );

    // Broken file: text output must include warning line.
    let broken_text_out = Command::new(DEVMAP)
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", FRESHNESS_CEILING_MS)
        .args(["skeleton", "broken.rs"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        broken_text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&broken_text_out.stderr)
    );
    let broken_text = String::from_utf8_lossy(&broken_text_out.stdout);
    assert!(
        broken_text.contains("warning:") && broken_text.contains("partial parse"),
        "expected warning in CLI text output, got:\n{broken_text}"
    );

    // Clean file: JSON omits walk_incomplete, text output has no warning.
    let clean_json_out = Command::new(DEVMAP)
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", FRESHNESS_CEILING_MS)
        .args(["--json", "skeleton", "clean.rs"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        clean_json_out.status.success(),
        "{}",
        String::from_utf8_lossy(&clean_json_out.stderr)
    );
    let clean_json: serde_json::Value = serde_json::from_slice(&clean_json_out.stdout).unwrap();
    assert!(
        clean_json.get("walk_incomplete").is_none(),
        "clean file must omit walk_incomplete: {clean_json}"
    );

    let clean_text_out = Command::new(DEVMAP)
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", FRESHNESS_CEILING_MS)
        .args(["skeleton", "clean.rs"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(
        clean_text_out.status.success(),
        "{}",
        String::from_utf8_lossy(&clean_text_out.stderr)
    );
    let clean_text = String::from_utf8_lossy(&clean_text_out.stdout);
    assert!(
        !clean_text.contains("warning:"),
        "clean file text skeleton should not emit a warning:\n{clean_text}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Write-hook blast adversarial cases: never exit 2; name why the list is short.
#[test]
fn post_tool_use_blast_names_why_the_list_is_short() {
    let root = scratch("write-blast");
    std::fs::write(
        root.join("mod.py"),
        "import os\n\ndef alpha():\n    return 1\n\ndef beta():\n    return 2\n",
    )
    .unwrap();
    std::fs::write(root.join("other.py"), "def gamma():\n    return 3\n").unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());

    let outside = run_hook(
        "post-tool-use",
        serde_json::to_string(&json!({
            "cwd": root.to_string_lossy(),
            "file_path": root.join("mod.py").to_string_lossy(),
            "edits": [{"old_string": "import os", "new_string": "import sys"}],
        }))
        .unwrap()
        .as_bytes(),
        &[],
    );
    assert_eq!(outside.code, Some(0), "{}", outside.stderr);
    assert_ne!(outside.code, Some(2));
    if !outside.stdout.trim().is_empty() {
        assert!(
            outside.stdout.contains("unattributed")
                || outside.stdout.contains("complete: false")
                || outside.stdout.contains("pre-edit")
                || (outside.stdout.contains("DevMap blast skipped:")
                    && outside.stdout.contains("budget")),
            "outside-span edit must name incompleteness: {}",
            outside.stdout
        );
    }

    let two = run_hook(
        "post-tool-use",
        serde_json::to_string(&json!({
            "cwd": root.to_string_lossy(),
            "tool_input": {
                "command": format!(
                    "*** Update File: {}\n*** Update File: {}\n",
                    root.join("mod.py").display(),
                    root.join("other.py").display()
                )
            },
        }))
        .unwrap()
        .as_bytes(),
        &[],
    );
    assert_eq!(two.code, Some(0), "{}", two.stderr);
    assert_ne!(two.code, Some(2));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
include!("../../testsupport/restriction.rs");

/// A linked `codeintel/hooks` directory is refused. SessionStart (once per
/// session) says so in its context; the per-tool-call hook stays quiet; nothing
/// is written through the link.
#[cfg(unix)]
#[test]
fn a_linked_hooks_directory_is_reported_at_session_start_only() {
    let root = scratch("linked-hooks-notice");
    seed_store(&root);
    let victim = root.join("victim");
    std::fs::create_dir_all(&victim).unwrap();
    let hooks = root.join(".devcouncil/codeintel/hooks");
    std::os::unix::fs::symlink(&victim, &hooks).unwrap();
    let pre = json!({
        "hook_event_name": "PreToolUse",
        "session_id": "linked-hooks",
        "cwd": root.to_string_lossy(),
        "tool_name": "Read",
        "tool_input": {"file_path": root.join("a.py").to_string_lossy()},
    });
    let pre_run = run_hook(
        "pre-tool-use",
        serde_json::to_string(&pre).unwrap().as_bytes(),
        &[],
    );
    let start = json!({
        "cursor_version": "3.20.7",
        "hook_event_name": "sessionStart",
        "workspace_roots": [root.to_string_lossy()],
    });
    let start_run = run_hook(
        "session-start",
        serde_json::to_string(&start).unwrap().as_bytes(),
        &[],
    );
    let written = std::fs::read_dir(&victim).unwrap().count();
    let _ = std::fs::remove_dir_all(&root);
    assert_eq!(pre_run.code, Some(0), "{}", pre_run.stderr);
    assert!(
        pre_run.stderr.trim().is_empty(),
        "the per-tool-call hook must stay quiet: {:?}",
        pre_run.stderr
    );
    assert_eq!(start_run.code, Some(0), "{}", start_run.stderr);
    let value: serde_json::Value = serde_json::from_str(start_run.stdout.trim())
        .unwrap_or_else(|err| panic!("session-start json ({err}): {:?}", start_run.stdout));
    let context = value["additional_context"].as_str().unwrap_or("");
    assert!(
        context.contains("are refused") && context.contains("hooks"),
        "SessionStart must name the refused marker directory: {context:?}"
    );
    assert_eq!(written, 0, "a marker was written through the link");
}

/// `devmap status` stays report-only on a drifted tree: even with
/// `--auto-rebuild`, which covers only payload-obsolete and schema-behind
/// stores, a moved tree is reported and not rebuilt. The SessionStart hook is
/// the one that starts the catch-up (next test).
#[test]
fn status_reports_a_drifted_tree_and_does_not_rebuild_it() {
    let root = scratch("status-drift");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let before = generation_id(&root).expect("a built store reports a generation");
    std::fs::write(
        root.join("a.py"),
        "def a():\n    return 2\n\n\ndef b():\n    return a() + 1\n",
    )
    .unwrap();

    let out = Command::new(DEVMAP)
        .arg("--root")
        .arg(&root)
        .args(["--json", "status", "--auto-rebuild"])
        .output()
        .unwrap();
    let status: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("status prints one JSON document");

    assert_eq!(
        status["source_freshness"]["fresh"],
        json!(false),
        "the edit was not seen as drift: {status}"
    );
    assert_eq!(
        status.get("source_freshness_verified"),
        Some(&json!(false)),
        "{status}"
    );
    assert_eq!(status.get("is_fresh"), Some(&json!(false)), "{status}");
    assert_eq!(
        generation_id(&root),
        Some(before),
        "status rebuilt a drifted tree: a read path wrote the store"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// SessionStart on a tree edited since the last build (a Bash-style edit no
/// PostToolUse saw) starts a background rebuild, says so in the context it
/// returns, and `status` then reaches fresh on a higher generation.
#[test]
fn session_start_catches_up_a_drifted_index_in_the_background() {
    let root = scratch("session-start-drift");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    assert!(Command::new(DEVMAP)
        .args(["--json", "build", "."])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    let before = generation_id(&root).expect("a built store reports a generation");
    std::fs::write(
        root.join("a.py"),
        "def a():\n    return 2\n\n\ndef b():\n    return a() + 1\n",
    )
    .unwrap();

    let payload = serde_json::to_string(&json!({
        "cwd": root.to_string_lossy(),
        "session_id": "drift-catch-up",
        "hook_event_name": "SessionStart",
    }))
    .unwrap();
    let run = run_hook("session-start", payload.as_bytes(), &[]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert!(
        run.stdout.contains("rebuilding in the background") && run.stdout.contains("lower bound"),
        "the context does not say a rebuild was started: {}",
        run.stdout
    );

    let after = wait_for_quiescence(&root);
    assert!(
        after > before,
        "no rebuild ran: generation {before} -> {after}"
    );
    let status = Command::new(DEVMAP)
        .arg("--root")
        .arg(&root)
        .args(["--json", "status"])
        .output()
        .unwrap();
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status.get("is_fresh"), Some(&json!(true)), "{status}");
    let _ = std::fs::remove_dir_all(&root);
}
