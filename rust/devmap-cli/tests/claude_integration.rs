//! `devmap claude …` end to end: what it emits, what it refuses, and whether
//! the artifacts are the ones Claude Code actually accepts.
//!
//! Driven through the binary rather than the module, because the parts most
//! worth guarding are the ones a unit test cannot see: the subcommand list the
//! hooks name is the parser's own, the exit code is what a CI step reads, and
//! the bundle is a directory on disk that another program has to parse.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const DEVMAP: &str = env!("CARGO_BIN_EXE_devmap");

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-claude-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Run {
    status: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn json(&self) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|err| {
            panic!(
                "stdout is not JSON ({err}):\nstdout: {}\nstderr: {}",
                self.stdout, self.stderr
            )
        })
    }
    fn ok(&self) -> &Self {
        assert_eq!(
            self.status,
            Some(0),
            "expected success\nstdout: {}\nstderr: {}",
            self.stdout,
            self.stderr
        );
        self
    }
}

fn devmap(args: &[&str]) -> Run {
    // Never from inside the repository: the emitted command must be an
    // absolute path *outside* the working directory's repository, and a
    // checkout-local build tree is inside it.
    let out = Command::new(DEVMAP)
        .args(args)
        .current_dir(std::env::temp_dir())
        .output()
        .expect("devmap binary runs");
    Run {
        status: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

// ---------------------------------------------------------------------------
// What is emitted
// ---------------------------------------------------------------------------

/// Every emitted handler must be shell-form, absolute-path, and name
/// `devmap hook <event>`. No `args`/`async`/`${CLAUDE_PROJECT_DIR}` — Cursor
/// drops args (bare `devmap` exits 2 and blocks), Codex ignores async.
#[test]
fn emitted_hooks_are_shell_form_absolute_hook_commands() {
    let block = devmap(&["--json", "claude", "hooks"]).ok().json();
    let hooks = block["hooks"].as_object().expect("hooks object");
    assert!(!hooks.is_empty(), "no hooks emitted at all");

    for (event, groups) in hooks {
        for group in groups.as_array().expect("groups array") {
            for handler in group["hooks"].as_array().expect("handlers array") {
                assert_eq!(handler["type"], "command", "{event}");
                assert!(
                    handler.get("args").is_none(),
                    "{event}: args must not be emitted: {handler}"
                );
                assert!(
                    handler.get("async").is_none(),
                    "{event}: async must not be emitted: {handler}"
                );
                let command = handler["command"].as_str().expect("command string");
                assert!(
                    command.contains(" hook "),
                    "{event}: shell-form must invoke `hook`: {command}"
                );
                assert!(
                    !command.contains("${CLAUDE_PROJECT_DIR}"),
                    "{event}: placeholder must not appear; discovery is inside hook: {command}"
                );
                // Leading single-quoted absolute path. Double quotes would still
                // expand `$(...)` and backticks when the host shell runs it. On
                // Windows the shell is PowerShell, which needs its call operator.
                let opening = if cfg!(windows) {
                    assert_eq!(handler["shell"], "powershell", "{event}: {handler}");
                    "& '"
                } else {
                    "'"
                };
                let rest = command.strip_prefix(opening).unwrap_or_else(|| {
                    panic!("{event}: executable must be single-quoted: {command}")
                });
                let path_end = rest.find('\'').unwrap_or(0);
                let path = &rest[..path_end];
                assert!(
                    Path::new(path).is_absolute(),
                    "{event}: command must start with an absolute path: {command}"
                );
                assert!(
                    !path.starts_with(r"\\?\"),
                    "{event}: a host shell takes the ordinary spelling: {command}"
                );
                if event == "SessionEnd" {
                    let timeout = handler["timeout"].as_u64().expect("SessionEnd timeout");
                    assert!(
                        timeout <= 3,
                        "{event}: SessionEnd timeout must be ≤ 3: {timeout}"
                    );
                }
            }
        }
    }
}

/// Dev Map installs nothing on an event that decides an authorization outcome.
///
/// This is the guard, not a comment. `PreToolUse`, `PermissionRequest` and
/// `PermissionDenied` are the three events whose output can allow, deny, alter
/// a tool's input, or write permission rules. A code index has nothing to say
/// there, and an entry added to the table later would widen what Dev Map is
/// able to approve without anyone deciding to.
#[test]
fn no_emitted_hook_sits_on_an_event_that_can_decide_a_permission() {
    // Read from the binary's own table rather than copied here: a second list
    // of "which events are the authorization surface" is one that can be
    // shortened on one side without the other noticing.
    let coverage = devmap(&["--json", "claude", "events"]).ok().json();
    let deciding: Vec<String> = coverage["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["decides_permission"] == true)
        .map(|row| row["event"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        deciding,
        ["PreToolUse", "PermissionRequest", "PermissionDenied"],
        "the documented set of permission-deciding events changed; a hook added to a \
         newly-deciding event would slip past this guard"
    );

    let block = devmap(&["--json", "claude", "hooks"]).ok().json();
    for event in &deciding {
        assert!(
            block["hooks"].get(event).is_none(),
            "{event} decides an authorization outcome; Dev Map must not install there"
        );
    }
    // And nothing emitted may carry a decision field even on a non-deciding
    // event, which is the other half of the same rule.
    let text = block.to_string();
    for field in [
        "permissionDecision",
        "updatedPermissions",
        "updatedInput",
        "bypassPermissions",
        "setMode",
    ] {
        assert!(
            !text.contains(field),
            "emitted config must contain no permission-decision field, found {field}"
        );
    }
}

/// Detached work lives inside `devmap hook`; emitted handlers must not claim
/// `async` (Cursor/Codex do not honour it).
#[test]
fn emitted_hooks_carry_no_async_field() {
    let block = devmap(&["--json", "claude", "hooks"]).ok().json();
    for groups in block["hooks"].as_object().unwrap().values() {
        for group in groups.as_array().unwrap() {
            for handler in group["hooks"].as_array().unwrap() {
                assert!(
                    handler.get("async").is_none(),
                    "async must not be emitted: {handler}"
                );
            }
        }
    }
    let refused = Command::new(DEVMAP)
        .args(["claude", "validate"])
        .arg({
            let dir = scratch("args-refuse");
            let path = dir.join("hooks.json");
            std::fs::write(
                &path,
                r#"{"hooks":{"PostToolUse":[{"matcher":"Write","hooks":[{"type":"command","command":"/x hook post-tool-use","args":["x"]}]}]}}"#,
            )
            .unwrap();
            path
        })
        .output()
        .unwrap();
    assert_ne!(
        refused.status.code(),
        Some(0),
        "validate must refuse args: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

/// The SessionStart hook must succeed on a repository that has never been
/// indexed, because that is exactly when a user first configures the host.
///
/// `SessionStart` is one of the events whose exit-0 stdout becomes context
/// Claude can see; a non-zero exit instead renders a "hook error" notice in the
/// transcript that Claude never reads. So "no index yet" has to come back as a
/// successful answer that names the fix, not as a failure.
#[test]
fn the_session_start_hook_succeeds_and_says_so_on_an_unindexed_repository() {
    let dir = scratch("fresh");
    let db = devmap_extract::paths::store_path(&dir);
    let out = Command::new(DEVMAP)
        .arg("--db")
        .arg(&db)
        .args(["--json", "status"])
        .output()
        .expect("devmap runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        out.status.code(),
        Some(0),
        "a fresh clone must not turn every session's first hook into an error notice: \
         {stdout}"
    );
    let report: Value = serde_json::from_str(&stdout).expect("status prints JSON");
    assert_eq!(report["is_fresh"], false);
    assert!(
        report["degraded_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("devmap build"),
        "the context handed to Claude must name the fix: {stdout}"
    );
    assert!(
        !db.exists(),
        "reading status must not create the store it reports as missing"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// SessionEnd's report must succeed without an index: the hook cannot turn
/// teardown into an error notice, and it must not create a store just to say
/// nothing was queried.
#[test]
fn session_report_succeeds_on_an_unindexed_repository() {
    let dir = scratch("session-fresh");
    let db = devmap_extract::paths::store_path(&dir);
    let out = Command::new(DEVMAP)
        .arg("--db")
        .arg(&db)
        .arg("session-report")
        .output()
        .expect("devmap runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(0),
        "session-report on a fresh clone must exit 0\nstdout: {stdout}\nstderr: {stderr}"
    );
    assert!(
        stdout.contains("no queries") || stdout.contains("DevMap session"),
        "the hook must say what happened: {stdout}"
    );
    assert!(
        !db.exists(),
        "session-report must not create the store it did not need"
    );
    let last = Command::new(DEVMAP)
        .arg("--db")
        .arg(&db)
        .arg("session-report")
        .arg("--last")
        .output()
        .expect("devmap runs");
    assert_eq!(
        last.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&last.stderr)
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn emitted_hooks_include_session_end_report() {
    let block = devmap(&["--json", "claude", "hooks"]).ok().json();
    let end = block["hooks"]["SessionEnd"]
        .as_array()
        .expect("SessionEnd group");
    let command = end[0]["hooks"][0]["command"].as_str().expect("command");
    assert!(
        command.contains("hook session-end"),
        "SessionEnd must run hook session-end: {command}"
    );
    let start = block["hooks"]["SessionStart"]
        .as_array()
        .expect("SessionStart groups");
    assert_eq!(start.len(), 1, "one matcher group: {start:?}");
    let start_handlers = start[0]["hooks"].as_array().expect("handlers");
    assert_eq!(
        start_handlers.len(),
        1,
        "SessionStart consolidates into one hook session-start: {start_handlers:?}"
    );
    assert!(
        start_handlers[0]["command"]
            .as_str()
            .unwrap()
            .contains("hook session-start"),
        "{start_handlers:?}"
    );
}

#[test]
fn plugin_manifest_points_at_bundled_skills() {
    let dir = scratch("skills-manifest");
    let out = dir.join("claude-plugin");
    devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()]).ok();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(out.join("devmap/.claude-plugin/plugin.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest["skills"], "./skills");
    let skill = out.join("devmap/skills/devmap/SKILL.md");
    let body = std::fs::read_to_string(&skill).expect("preference skill");
    assert!(
        body.contains("Prefer DevMap for the questions it can answer"),
        "{body}"
    );
    assert!(body.contains("devmap paths --json"), "{body}");
    assert!(!body.contains("Do not use GitNexus"), "{body}");
    std::fs::remove_dir_all(&dir).ok();
}

/// Coverage is reported as both numbers, over every documented event.
#[test]
fn coverage_names_every_event_and_never_reports_a_subset_as_the_whole() {
    let report = devmap(&["--json", "claude", "events"]).ok().json();
    let total = report["events_total"].as_u64().expect("events_total");
    let handled = report["events_handled"].as_u64().expect("events_handled");
    let events = report["events"].as_array().expect("events array");
    assert_eq!(total as usize, events.len());
    assert_eq!(
        total, 33,
        "the documented surface is 33 events; a different count means this build's \
         table has drifted from the reference"
    );
    assert!(handled >= 1 && handled < total, "{handled} of {total}");
    for row in events {
        assert!(
            !row["reason"].as_str().unwrap_or("").is_empty(),
            "every event needs a stated decision, handled or not: {row}"
        );
    }
}

// ---------------------------------------------------------------------------
// Adversarial: the filesystem
// ---------------------------------------------------------------------------

#[test]
fn the_bundle_is_written_atomically_and_re_running_changes_nothing() {
    let dir = scratch("bundle");
    let out = dir.join("claude-plugin");
    let first = devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()])
        .ok()
        .json();
    let files = first["files"].as_array().expect("files");
    let json_files: Vec<&Value> = files
        .iter()
        .filter(|f| f["path"].as_str().unwrap().ends_with(".json"))
        .collect();
    let skill_files: Vec<&Value> = files
        .iter()
        .filter(|f| f["path"].as_str().unwrap().ends_with("SKILL.md"))
        .collect();
    assert_eq!(json_files.len(), 9, "json files: {first}");
    assert_eq!(
        skill_files.len(),
        5,
        "the plugin must ship the DevMap agent skills, not only hooks: {first}"
    );
    // The mark is emitted with the manifest that names it. A bundle whose
    // `logo` points at a file the writer never wrote still parses and still
    // installs; it just shows nothing, and no manifest check would notice.
    let logo = files
        .iter()
        .find(|f| f["path"].as_str().unwrap().ends_with("assets/logo.png"))
        .unwrap_or_else(|| panic!("the bundle must ship the plugin mark: {first}"));
    let bytes = std::fs::read(logo["path"].as_str().unwrap()).expect("read logo");
    assert_eq!(
        &bytes[..8],
        b"\x89PNG\r\n\x1a\n",
        "the emitted mark must really be a PNG"
    );
    assert_eq!(
        first["changed"],
        files.len() as u64,
        "a fresh directory writes every file"
    );

    for file in files {
        let path = PathBuf::from(file["path"].as_str().unwrap());
        // Binary assets take the same atomic write as the documents, so the
        // temp-file check below still applies to them — only the text-shape
        // assertions do not.
        if path.extension().and_then(|e| e.to_str()) != Some("png") {
            let text = std::fs::read_to_string(&path).expect("emitted file is readable");
            if path.extension().and_then(|e| e.to_str()) == Some("json") {
                serde_json::from_str::<Value>(&text)
                    .unwrap_or_else(|e| panic!("{} is not valid JSON: {e}", path.display()));
            } else {
                assert!(
                    text.contains("name:"),
                    "{} is not a skill file: {text}",
                    path.display()
                );
            }
            assert!(text.ends_with('\n'), "{}", path.display());
        }
        // No temp file survived the write.
        assert!(
            !path.with_extension("tmp").exists(),
            "{} left a temp file behind",
            path.display()
        );
    }

    let second = devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()])
        .ok()
        .json();
    assert_eq!(
        second["changed"], 0,
        "re-emitting identical content must be a no-op, not a rewrite: {second}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// Concurrent emitters must not tear a file or lose to each other's rename.
#[test]
fn concurrent_emission_leaves_one_valid_bundle() {
    let dir = scratch("concurrent");
    let out = dir.join("claude-plugin");
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let out = out.clone();
            std::thread::spawn(move || {
                devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()])
            })
        })
        .collect();
    for handle in handles {
        let run = handle.join().expect("emitter thread");
        assert_eq!(
            run.status,
            Some(0),
            "a concurrent emitter failed\nstdout: {}\nstderr: {}",
            run.stdout,
            run.stderr
        );
    }
    let manifest = out.join("devmap/.claude-plugin/plugin.json");
    let text = std::fs::read_to_string(&manifest).expect("manifest exists");
    serde_json::from_str::<Value>(&text).expect("manifest is whole, not torn");
    // No process left a temp file stranded in the destination directory.
    let strays: Vec<_> = std::fs::read_dir(manifest.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(strays.is_empty(), "stranded temp files: {strays:?}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[cfg(unix)] // POSIX directory write bits; Windows directory read-only is not a write barrier.
fn an_unwritable_output_directory_fails_loudly_and_names_the_path() {
    let dir = scratch("readonly");
    let out = dir.join("locked");
    std::fs::create_dir_all(&out).unwrap();
    let mut perms = std::fs::metadata(&out).unwrap().permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        perms.set_mode(0o500); // r-x, no write
    }
    std::fs::set_permissions(&out, perms).unwrap();
    #[cfg(unix)]
    if !restriction_holds(&out) {
        return;
    }

    let run = devmap(&["claude", "plugin", "--out", out.to_str().unwrap()]);
    assert_ne!(run.status, Some(0), "stdout: {}", run.stdout);
    assert!(
        run.stderr.contains(out.to_str().unwrap()) || run.stderr.contains("could not write"),
        "the failure must name where it failed: {}",
        run.stderr
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&out).unwrap().permissions();
        perms.set_mode(0o700);
        std::fs::set_permissions(&out, perms).unwrap();
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
#[cfg(windows)]
fn a_read_only_output_file_is_refused_without_replacing_its_bytes() {
    let dir = scratch("readonly-file");
    let target = dir.join(".claude-plugin/marketplace.json");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    std::fs::write(&target, "preserve this file").unwrap();
    let original = std::fs::metadata(&target).unwrap().permissions();
    let mut perms = original.clone();
    perms.set_readonly(true);
    std::fs::set_permissions(&target, perms).unwrap();
    let run = devmap(&["claude", "plugin", "--out", dir.to_str().unwrap()]);
    assert_ne!(run.status, Some(0), "{}", run.stdout);
    assert!(run.stderr.contains("marketplace.json"), "{}", run.stderr);
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "preserve this file"
    );
    std::fs::set_permissions(&target, original).unwrap();
    std::fs::remove_dir_all(dir).unwrap();
}

/// A non-UTF-8 store path is refused rather than written through
/// `Path::display()`, whose replacement characters would name no file on disk.
#[cfg(unix)]
#[test]
fn a_non_utf8_store_path_is_refused_rather_than_silently_mangled() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let raw = OsStr::from_bytes(b".devcouncil/\xff\xfe/devmap.sqlite");
    // `mcp --print-config` is now the only command that turns a caller-named
    // store into JSON, and it is the entry an agent host is configured from: a
    // mangled `args` there points the host at a store that does not exist, and
    // the host reports only that the server would not start.
    //
    // `claude hooks` and `claude plugin` used to be checked here too. Neither
    // carries a store path any more — a hook anchors with `--root`, and the
    // plugin's MCP entry omits `--db` so the server resolves from roots/cwd — so
    // they moved to `installed_artifacts_carry_no_store_path_to_mangle`, which
    // asserts the absence rather than leaving it implied.
    let out = Command::new(DEVMAP)
        .arg("--db")
        .arg(raw)
        .args(["mcp", "--print-config"])
        // Outside the repository: the printed command is checked against it.
        .current_dir(std::env::temp_dir())
        .output()
        .expect("devmap runs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_ne!(
        out.status.code(),
        Some(0),
        "a path JSON cannot carry must fail, not be emitted lossily: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not valid UTF-8"),
        "the refusal must say why: {stderr}"
    );
    // And the lossy form must not appear anywhere in what was produced.
    assert!(
        !stdout.contains('\u{FFFD}'),
        "no replacement character may reach the output"
    );
}

/// The installed artifacts carry no store path, so none can be mangled into one.
///
/// The stronger half of the test above, and the reason two commands were taken
/// out of it: both are emitted successfully even when `--db` names bytes JSON
/// cannot carry, because a hook writes the project *root* and the MCP entry
/// writes nothing — the store is discovered at fire time, by the same resolution
/// the CLI uses.
#[cfg(unix)]
#[test]
fn installed_artifacts_carry_no_store_path_to_mangle() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let raw = OsStr::from_bytes(b".devcouncil/\xff\xfe/devmap.sqlite");
    for args in [
        vec!["--json", "claude", "hooks"],
        vec!["--json", "claude", "plugin", "--dry-run"],
    ] {
        let out = Command::new(DEVMAP)
            .arg("--db")
            .arg(raw)
            .args(&args)
            // Outside the repository: the emitted command is checked against it.
            .current_dir(std::env::temp_dir())
            .output()
            .expect("devmap runs");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{args:?} names no store, so an unusable --db cannot fail it: {stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !stdout.contains('\u{FFFD}'),
            "{args:?}: no replacement character may reach the output: {stdout}"
        );
        assert!(
            !stdout.contains("devmap.sqlite") && !stdout.contains("--db"),
            "{args:?}: an installed artifact must carry no store path at all: {stdout}"
        );
    }
}

#[test]
fn validating_a_missing_or_unparsable_file_fails_rather_than_passing() {
    let dir = scratch("validate");
    let missing = dir.join("nope.json");
    let run = devmap(&["claude", "validate", missing.to_str().unwrap()]);
    assert_ne!(run.status, Some(0));
    assert!(run.stderr.contains("could not read"), "{}", run.stderr);

    let garbage = dir.join("garbage.json");
    std::fs::write(&garbage, "{not json").unwrap();
    let run = devmap(&["claude", "validate", garbage.to_str().unwrap()]);
    assert_ne!(run.status, Some(0));
    assert!(run.stderr.contains("not valid JSON"), "{}", run.stderr);

    // A well-formed JSON document that is none of the three shapes must not
    // report a clean bill of health for a file nothing examined.
    let stranger = dir.join("stranger.json");
    std::fs::write(&stranger, r#"{"unrelated": true}"#).unwrap();
    let run = devmap(&["claude", "validate", stranger.to_str().unwrap()]);
    assert_ne!(
        run.status,
        Some(0),
        "an unrecognized document is not a passing one: {}",
        run.stdout
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The validator's exit code is what a CI step reads, so it has to move.
#[test]
fn validate_exits_nonzero_on_a_bad_document_and_strict_promotes_warnings() {
    let dir = scratch("exit");
    let bad = dir.join("bad-hooks.json");
    std::fs::write(
        &bad,
        r#"{"hooks":{"PostToolUsage":[{"hooks":[{"type":"command","command":"x"}]}]}}"#,
    )
    .unwrap();
    let run = devmap(&["claude", "validate", bad.to_str().unwrap()]);
    assert_eq!(run.status, Some(1), "stdout: {}", run.stdout);
    assert!(run.stdout.contains("not a Claude Code hook event"));

    // Warning-only: clean by default, failing under --strict.
    let warn = dir.join("warn-manifest.json");
    std::fs::write(&warn, r#"{"name":"devmap","surprise":1}"#).unwrap();
    assert_eq!(
        devmap(&["claude", "validate", warn.to_str().unwrap()]).status,
        Some(0)
    );
    assert_eq!(
        devmap(&["claude", "validate", warn.to_str().unwrap(), "--strict"]).status,
        Some(1),
        "--strict must change the verdict, or it is decoration"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// What we emit is what we accept: every bundle file passes our own validator
/// in strict mode.
#[test]
fn every_emitted_file_passes_our_own_validator_in_strict_mode() {
    let dir = scratch("selfcheck");
    let out = dir.join("claude-plugin");
    let emitted = devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()])
        .ok()
        .json();
    let mut skipped_assets = 0usize;
    for file in emitted["files"].as_array().unwrap() {
        let path = file["path"].as_str().unwrap();
        let file_name = Path::new(path).file_name().and_then(|n| n.to_str());
        if matches!(file_name, Some(".mcp.json" | "mcp.json" | "SKILL.md")) {
            continue; // MCP config and skills are not hook/manifest/marketplace JSON
        }
        if path.ends_with(".png") {
            // Not JSON, so the validator has nothing to say — but "skipped"
            // must not read the same as "passed". Check what can be checked:
            // that the bytes are the image the manifest promises.
            let bytes = std::fs::read(path).expect("read asset");
            assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{path} is not a PNG");
            skipped_assets += 1;
            continue;
        }
        let run = devmap(&["claude", "validate", path, "--strict"]);
        assert_eq!(
            run.status,
            Some(0),
            "{path}\n{}\n{}",
            run.stdout,
            run.stderr
        );
    }
    assert_eq!(
        skipped_assets, 1,
        "the loop must have actually reached the mark; a bundle that stopped \
         emitting it would otherwise pass this test by having nothing to skip"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// The product's name and mark land in the manifests that read them — and
/// only those.
///
/// Three hosts, three dialects, and they disagree about branding. Claude Code
/// renders `displayName` and documents no logo field at all; Cursor reads
/// both. The Agent Plugins schema that the portable manifest declares sets
/// `additionalProperties: false`, so a `logo` copied there does not degrade
/// to "ignored" — it makes a conformant client reject the package. Pinning
/// where each key may appear is the only thing that keeps a later edit from
/// "helpfully" adding the logo everywhere.
#[test]
fn the_plugin_is_branded_in_the_manifests_that_render_branding() {
    let dir = scratch("branding");
    let out = dir.join("claude-plugin");
    devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()]).ok();

    let read = |rel: &str| -> Value {
        let text =
            std::fs::read_to_string(out.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {rel}: {e}"))
    };

    // The browser lists the marketplace entry, which carries its own
    // displayName rather than reading the plugin manifest's — so branding one
    // and not the other still shows the slug where users actually look.
    let marketplace = read(".claude-plugin/marketplace.json");
    let entry = &marketplace["plugins"][0];
    assert_eq!(entry["name"], "devmap");
    assert_eq!(
        entry["displayName"], "Dev Map",
        "the marketplace entry is what the plugin browser lists: {marketplace}"
    );

    let claude = read("devmap/.claude-plugin/plugin.json");
    assert_eq!(
        claude["name"], "devmap",
        "the install identifier must stay the slug"
    );
    assert_eq!(
        claude["displayName"], "Dev Map",
        "Claude Code renders displayName; without it the plugin list shows the slug"
    );
    assert!(
        claude.get("logo").is_none(),
        "Claude Code documents no logo field: {claude}"
    );

    let cursor = read("devmap/.cursor-plugin/plugin.json");
    assert_eq!(cursor["name"], "devmap");
    assert_eq!(cursor["displayName"], "Dev Map");
    assert_eq!(cursor["skills"], "./skills");
    assert_eq!(cursor["hooks"], "./hooks/hooks.json");
    assert_eq!(cursor["mcpServers"], "./.mcp.json");
    let logo = cursor["logo"]
        .as_str()
        .expect("cursor manifest names a logo");

    // The path is only a promise until it resolves to bytes inside the bundle.
    assert!(
        !logo.starts_with('/') && !logo.contains(".."),
        "logo must be package-relative and stay inside it: {logo:?}"
    );
    let resolved = out.join("devmap").join(logo);
    let bytes = std::fs::read(&resolved)
        .unwrap_or_else(|e| panic!("the manifest names {logo}, which is not there: {e}"));
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n", "{logo} is not a PNG");

    let codex = read("devmap/.codex-plugin/plugin.json");
    assert_eq!(codex["name"], "devmap");
    assert_eq!(codex["hooks"], "./hooks/hooks.json");
    assert_eq!(codex["mcpServers"], "./.mcp.json");
    assert_eq!(codex["skills"], "./skills");

    // Portable Agent Plugins 1.0.0 root manifests (Antigravity + spec clients).
    let portable = read("devmap/plugin.json");
    assert_eq!(
        portable["$schema"],
        "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json"
    );
    assert_eq!(portable["name"], "devmap");
    assert!(
        portable.get("logo").is_none() && portable.get("displayName").is_none(),
        "Agent Plugins 1.0.0 sets additionalProperties: false: {portable}"
    );
    let portable_mcp = read("devmap/mcp.json");
    assert_eq!(
        portable_mcp["$schema"],
        "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json"
    );
    assert!(
        portable_mcp["mcpServers"]["devmap"]["command"].is_string(),
        "root mcp.json must expose devmap server: {portable_mcp}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// Contract: the emitted table against the documented surface
// ---------------------------------------------------------------------------

/// Every documented event, frozen as a literal.
///
/// This was a differential against DevCouncil's Python emitter until Phase 7
/// deleted it. A second implementation is the better oracle and it is gone, so
/// what replaces it is a frozen list rather than a re-derivation from
/// `HOOK_EVENTS` — asserting the table against itself would pass on any rename
/// and prove nothing. Updating this list is the deliberate act of accepting that
/// the host's event universe moved; the documentation at
/// <https://code.claude.com/docs/en/hooks#hook-events> decides.
const DOCUMENTED_EVENTS: &[&str] = &[
    "ConfigChange",
    "CwdChanged",
    "DirectoryAdded",
    "Elicitation",
    "ElicitationResult",
    "FileChanged",
    "InstructionsLoaded",
    "MessageDisplay",
    "Notification",
    "PermissionDenied",
    "PermissionRequest",
    "PostCompact",
    "PostModelSwitch",
    "PostToolBatch",
    "PostToolUse",
    "PostToolUseFailure",
    "PreCompact",
    "PreModelSwitch",
    "PreToolUse",
    "SessionEnd",
    "SessionStart",
    "Setup",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "TaskCompleted",
    "TaskCreated",
    "TeammateIdle",
    "UserPromptExpansion",
    "UserPromptSubmit",
    "WorktreeCreate",
    "WorktreeRemove",
];

/// The emitted contract must match the documented surface field by field:
/// which event names exist, and what `SessionStart` accepts.
///
/// An event missing from the table is one Dev Map never decided about; an event
/// in the table that the host does not have is a handler that never fires.
#[test]
fn the_event_contract_matches_the_documented_surface() {
    let expected: Vec<String> = DOCUMENTED_EVENTS.iter().map(|e| e.to_string()).collect();

    let ours = devmap(&["--json", "claude", "events"]).ok().json();
    let mut rust_events: Vec<String> = ours["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["event"].as_str().unwrap().to_string())
        .collect();
    rust_events.sort();

    assert_eq!(
        rust_events, expected,
        "the emitted event table and the documented surface disagree; \
         https://code.claude.com/docs/en/hooks#hook-events decides which is right"
    );

    // SessionStart's alternation list is exact-matched, so a missing entry never
    // fires and nothing reports it. All five sources, spelled out.
    let block = devmap(&["--json", "claude", "hooks"]).ok().json();
    let rust_session = block["hooks"]["SessionStart"][0]["matcher"]
        .as_str()
        .expect("SessionStart matcher");
    assert_eq!(
        rust_session, "startup|resume|clear|compact|fork",
        "a SessionStart source missing from the alternation never fires"
    );
}

/// Both emitters must agree that `timeout` is seconds.
///
/// The unit is the field's whole failure mode: the Python layer's plugin
/// generator once shipped 10000 and 150000 as if they were milliseconds, which
/// Claude Code read as a 2.8-hour and a 41.7-hour bound. Nothing in either
/// artifact says "seconds", so the only check is that every emitted number is
/// small enough to be one.
#[test]
fn every_emitted_timeout_is_plausible_as_seconds() {
    let block = devmap(&["--json", "claude", "hooks"]).ok().json();
    let mut seen = 0;
    for groups in block["hooks"].as_object().unwrap().values() {
        for group in groups.as_array().unwrap() {
            for handler in group["hooks"].as_array().unwrap() {
                if let Some(timeout) = handler.get("timeout") {
                    let secs = timeout.as_u64().expect("timeout is a whole number");
                    assert!(
                        (1..=600).contains(&secs),
                        "{secs} is outside the documented per-hook range for a command \
                         handler; a millisecond value would land here"
                    );
                    seen += 1;
                }
            }
        }
    }
    assert!(seen > 0, "no timeout was checked at all");
}

/// The plugin manifest must carry every identity field, so an installed Dev Map
/// plugin can tell a user its terms and origin.
///
/// Frozen as a literal for the reason [`DOCUMENTED_EVENTS`] is: this compared
/// against DevCouncil's Python bundle until Phase 7 removed it.
#[test]
fn the_plugin_manifest_carries_every_identity_field() {
    let dir = scratch("identity");
    let out = dir.join("claude-plugin");
    devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()]).ok();
    let manifest: Value = serde_json::from_str(
        &std::fs::read_to_string(out.join("devmap/.claude-plugin/plugin.json")).unwrap(),
    )
    .unwrap();

    for key in [
        "name",
        "description",
        "version",
        "author",
        "homepage",
        "repository",
        "license",
        "keywords",
    ] {
        assert!(
            manifest.get(key).is_some(),
            "the manifest omits {key}, so an installed plugin cannot state its \
             origin or terms: {manifest}"
        );
    }
    assert_eq!(
        manifest["license"], "MIT OR Apache-2.0",
        "both bundles ship the repository's own license"
    );
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// Acceptance: the real thing
// ---------------------------------------------------------------------------

/// The bundle passes `claude plugin validate --strict`.
///
/// Ignored by default because it needs the `claude` binary, which a CI runner
/// does not have. `ignored` is reported by `cargo test` as its own count, so it
/// can never be mistaken for a pass — unlike a body that returns early. Run it
/// with `cargo test -p devmap-cli -- --ignored`.
#[test]
#[ignore = "requires the `claude` CLI on PATH; run with --ignored"]
fn the_emitted_bundle_passes_claude_plugin_validate_strict() {
    let dir = scratch("accept");
    let out = dir.join("claude-plugin");
    devmap(&["--json", "claude", "plugin", "--out", out.to_str().unwrap()]).ok();

    for target in [out.join("devmap"), out.clone()] {
        let result = Command::new("claude")
            .args(["plugin", "validate"])
            .arg(&target)
            .args(["--strict", "--json"])
            .output()
            .expect("`claude` is on PATH");
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert_eq!(
            result.status.code(),
            Some(0),
            "claude plugin validate --strict rejected {}\nstdout: {stdout}\nstderr: {}",
            target.display(),
            String::from_utf8_lossy(&result.stderr)
        );
        let report: Value = serde_json::from_str(&stdout).expect("--json report");
        assert_eq!(report["success"], true, "{stdout}");
    }
    std::fs::remove_dir_all(&dir).ok();
}

#[cfg(unix)]
include!("../../testsupport/restriction.rs");
