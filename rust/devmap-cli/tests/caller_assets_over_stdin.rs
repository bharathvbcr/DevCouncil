//! The two stdin contracts DevCouncil's Go host drives: `devmap skills install
//! --library-stdin` and `devmap integrate <host> --servers-stdin`.
//!
//! Driven through the binary because that is the seam: Go passes a JSON
//! document on stdin and reads the JSON report and the exit code, and nothing
//! in a unit test sees either. The cross-process lock is here for the same
//! reason — threads in one process cannot show that a second `devmap` honours
//! it, and separate processes are how the receipt is raced in the field.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const DEVMAP: &str = env!("CARGO_BIN_EXE_devmap");

/// `skills::DEFAULT_DESTINATIONS`: where an install with no `--destination`
/// writes. The binary has no library target to import it from, so it is
/// restated here; every host directory below must receive the skills.
const DEFAULT_SKILL_DIRS: [&str; 4] = [
    ".claude/skills",
    ".cursor/skills",
    ".agents/skills",
    ".opencode/skills",
];

/// The registered server's executable, absolute on the host: `/opt/...` is
/// rooted but not absolute on Windows, and the server is refused there.
fn server_command() -> &'static str {
    if cfg!(windows) {
        r"C:\opt\devcouncil\bin\devcouncil"
    } else {
        "/opt/devcouncil/bin/devcouncil"
    }
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "devmap-stdin-{tag}-{}-{}",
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

/// Run devmap with `stdin` piped in. HOME is a scratch directory so nothing
/// reaches the user's own host configs.
fn devmap(args: &[&str], stdin: &[u8], home: &Path) -> Run {
    let mut child = Command::new(DEVMAP)
        .args(args)
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        status: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn library(names: &[&str]) -> Vec<u8> {
    let skills: Vec<Value> = names
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "content": format!("---\nname: {name}\ndescription: Example\n---\nBody\n"),
            })
        })
        .collect();
    serde_json::to_vec(&json!({ "skills": skills })).unwrap()
}

#[test]
fn a_library_on_stdin_installs_those_skills_and_only_those() {
    let root = scratch("library");
    let home = scratch("library-home");
    let root_arg = root.to_str().unwrap();
    let run = devmap(
        &[
            "--json",
            "skills",
            "install",
            "--project-root",
            root_arg,
            "--library-stdin",
        ],
        &library(&["alpha", "beta"]),
        &home,
    );
    assert_eq!(run.status, Some(0), "{}", run.stderr);
    let report: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(
        report["written"].as_array().unwrap().len(),
        2 * DEFAULT_SKILL_DIRS.len(),
        "{report}"
    );
    for dir in DEFAULT_SKILL_DIRS {
        for skill in ["alpha", "beta"] {
            assert!(
                root.join(dir).join(skill).join("SKILL.md").is_file(),
                "{dir}/{skill} was not installed: {report}"
            );
        }
    }
    assert!(
        !root.join(".claude/skills/devmap/SKILL.md").exists(),
        "a library install also wrote DevMap's own skills"
    );

    let check = devmap(
        &[
            "--json",
            "skills",
            "install",
            "--project-root",
            root_arg,
            "--library-stdin",
            "--check",
        ],
        &library(&["alpha", "beta"]),
        &home,
    );
    assert_eq!(check.status, Some(0), "{}", check.stderr);

    let missing = devmap(
        &[
            "skills",
            "install",
            "--project-root",
            root_arg,
            "--library-stdin",
            "--check",
        ],
        &library(&["alpha", "gamma"]),
        &home,
    );
    assert_ne!(
        missing.status,
        Some(0),
        "a check with a missing skill passed"
    );
    assert!(!root.join(".claude/skills/gamma").exists(), "a check wrote");

    let malformed = devmap(
        &[
            "skills",
            "install",
            "--project-root",
            root_arg,
            "--library-stdin",
        ],
        b"{\"skills\": [{\"name\": \"x\"}]}",
        &home,
    );
    assert_ne!(
        malformed.status,
        Some(0),
        "a malformed library was accepted"
    );
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn concurrent_processes_keep_one_complete_receipt() {
    let root = scratch("contention");
    let home = scratch("contention-home");
    let root_arg = root.to_str().unwrap().to_string();
    let payload = library(&["portable"]);
    let failures: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..16)
            .map(|_| {
                scope.spawn(|| {
                    devmap(
                        &[
                            "skills",
                            "install",
                            "--project-root",
                            &root_arg,
                            "--library-stdin",
                        ],
                        &payload,
                        &home,
                    )
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|run| run.status != Some(0))
            .map(|run| run.stderr)
            .collect()
    });
    assert!(failures.is_empty(), "{failures:?}");
    let receipt: Value =
        serde_json::from_slice(&std::fs::read(root.join(".devcouncil-skills.json")).unwrap())
            .unwrap();
    assert_eq!(receipt["schema"], 1);
    assert_eq!(
        receipt["files"].as_object().unwrap().len(),
        DEFAULT_SKILL_DIRS.len(),
        "one entry per host directory: {receipt}"
    );
    assert!(
        !root.join(".devcouncil-skills.lock").exists(),
        "a lock was left behind"
    );
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn servers_on_stdin_are_registered_reported_and_checked() {
    let root = scratch("servers");
    let home = scratch("servers-home");
    // Warp's document lives under `.devcouncil/`, and DevMap resolves its
    // state directory to `.devcouncil/` only once that exists — so on a bare
    // tree the first apply writes guides naming `.devmap/` and the next one
    // rewrites them. Creating it first keeps this test about the servers.
    std::fs::create_dir_all(root.join(".devcouncil")).unwrap();
    let root_arg = root.to_str().unwrap();
    let command = server_command();
    let request = serde_json::to_vec(&json!({"servers": [{
        "name": "devcouncil",
        "command": command,
        "args": ["mcp"],
        "env": {"DEVCOUNCIL_PROJECT_ROOT": root_arg},
    }]}))
    .unwrap();
    let integrate = |extra: &[&str], stdin: &[u8]| {
        let mut args = vec![
            "--json",
            "integrate",
            "warp",
            "--project-root",
            root_arg,
            "--servers-stdin",
        ];
        args.extend_from_slice(extra);
        devmap(&args, stdin, &home)
    };

    let check = integrate(&["--check"], &request);
    assert_ne!(check.status, Some(0), "check passed on an empty tree");
    // The report still comes out, so a caller can say which file differs. It
    // is the first document; the CLI's error envelope follows it.
    let report: Value = serde_json::Deserializer::from_str(&check.stdout)
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(report["check_ok"], false);
    assert_eq!(report["servers"][0]["changed"], true, "{report}");

    let apply = integrate(&[], &request);
    assert_eq!(apply.status, Some(0), "{}", apply.stderr);
    let doc: Value = serde_json::from_slice(
        &std::fs::read(root.join(".devcouncil/integrations/warp-mcp.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(doc["devcouncil"]["command"], command);
    assert!(
        doc.get("devmap").is_some(),
        "DevMap's own entry is missing: {doc}"
    );

    let again = integrate(&["--check"], &request);
    assert_eq!(again.status, Some(0), "{}\n{}", again.stdout, again.stderr);

    // Refused before anything is written, DevMap's half included.
    let fresh = scratch("servers-refused");
    let refused = devmap(
        &[
            "integrate",
            "warp",
            "--project-root",
            fresh.to_str().unwrap(),
            "--servers-stdin",
        ],
        br#"{"servers":[{"name":"devcouncil","command":"devcouncil"}]}"#,
        &home,
    );
    assert_ne!(refused.status, Some(0), "a relative command was accepted");
    assert_eq!(
        std::fs::read_dir(&fresh).unwrap().count(),
        0,
        "a refused request wrote"
    );
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&fresh).ok();
    std::fs::remove_dir_all(&home).ok();
}

/// A document devmap will not rewrite must stop an apply before it writes
/// anything. A refused Cursor apply (JSONC `~/.cursor/mcp.json`) used to have
/// already written the guides, the skills and their receipt, and then printed
/// no receipt of any of it.
#[test]
fn a_refused_document_stops_an_apply_before_it_writes_anything() {
    let root = scratch("preflight");
    let home = scratch("preflight-home");
    std::fs::create_dir_all(home.join(".cursor")).unwrap();
    let jsonc = "// my servers\n{\"mcpServers\":{}}\n";
    std::fs::write(home.join(".cursor/mcp.json"), jsonc).unwrap();
    let root_arg = root.to_str().unwrap();

    let apply = devmap(
        &["--json", "integrate", "cursor", "--project-root", root_arg],
        b"",
        &home,
    );
    assert_ne!(apply.status, Some(0), "{}", apply.stdout);
    assert!(
        apply.stdout.contains("mcp.json") || apply.stderr.contains("mcp.json"),
        "the refusal must name the file:\n{}\n{}",
        apply.stdout,
        apply.stderr
    );
    let written: Vec<_> = std::fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        written.is_empty(),
        "a refused apply left files behind: {written:?}"
    );
    assert_eq!(
        std::fs::read_to_string(home.join(".cursor/mcp.json")).unwrap(),
        jsonc,
        "the user's document was touched"
    );
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}

fn servers_request(root: &Path) -> Vec<u8> {
    serde_json::to_vec(&json!({"servers": [{
        "name": "devcouncil",
        "command": server_command(),
        "args": ["mcp"],
        "env": {"DEVCOUNCIL_PROJECT_ROOT": root.to_str().unwrap()},
    }]}))
    .unwrap()
}

/// `integrate <host> --remove` takes back exactly the server entries an apply
/// registered, from exactly the documents it is pointed at, and leaves every
/// other byte of the user's documents alone. Nothing could undo an apply before.
#[test]
fn remove_takes_back_what_apply_registered_and_nothing_else() {
    let root = scratch("remove");
    let home = scratch("remove-home");
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let user_config = "# my codex config\nmodel = \"o5\"   # trailing comment\n\n\
                       [mcp_servers.other]\ncommand = \"x\"   # theirs\nargs = []\n";
    std::fs::write(home.join(".codex/config.toml"), user_config).unwrap();
    let root_arg = root.to_str().unwrap();
    let request = servers_request(&root);

    let apply = devmap(
        &[
            "--json",
            "integrate",
            "codex",
            "--project-root",
            root_arg,
            "--servers-stdin",
        ],
        &request,
        &home,
    );
    assert_eq!(apply.status, Some(0), "{}", apply.stderr);
    let after_apply = std::fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(
        after_apply.contains("[mcp_servers.devmap]"),
        "{after_apply}"
    );
    assert!(root.join(".codex/config.toml").is_file());

    let user_path = home.join(".codex/config.toml");
    let project_path = root.join(".codex/config.toml");
    let remove = |extra: &[&str]| {
        let mut args = vec![
            "--json",
            "integrate",
            "codex",
            "--project-root",
            root_arg,
            "--servers-stdin",
            "--remove",
        ];
        args.extend_from_slice(extra);
        devmap(&args, &request, &home)
    };

    // Pointed at no document it refuses: an undo with no receipt to follow
    // would have to guess, and it does not.
    let none = remove(&[]);
    assert_eq!(none.status, Some(2), "{}", none.stdout);
    assert_eq!(std::fs::read_to_string(&user_path).unwrap(), after_apply);

    // A check names what is still registered and fails.
    let check = remove(&["--check", "--only-path", user_path.to_str().unwrap()]);
    assert_ne!(check.status, Some(0), "{}", check.stdout);
    assert_eq!(std::fs::read_to_string(&user_path).unwrap(), after_apply);

    let removed = remove(&[
        "--only-path",
        user_path.to_str().unwrap(),
        "--only-path",
        project_path.to_str().unwrap(),
    ]);
    assert_eq!(removed.status, Some(0), "{}", removed.stderr);
    let report: Value = serde_json::from_str(&removed.stdout).unwrap();
    assert_eq!(report["check_ok"], true, "{report}");
    assert_eq!(
        std::fs::read_to_string(&user_path).unwrap(),
        user_config,
        "the user's own lines must come back byte for byte"
    );
    assert!(
        !project_path.exists(),
        "a document that held only our entry is deleted, not left empty"
    );

    // Idempotent: nothing left to remove.
    let again = remove(&["--check", "--only-path", user_path.to_str().unwrap()]);
    assert_eq!(again.status, Some(0), "{}\n{}", again.stdout, again.stderr);
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}

#[test]
fn remove_keeps_other_servers_and_keys_in_a_json_document() {
    let root = scratch("remove-json");
    let home = scratch("remove-json-home");
    let root_arg = root.to_str().unwrap();
    let doc = root.join(".agents/mcp_config.json");
    std::fs::create_dir_all(doc.parent().unwrap()).unwrap();
    let theirs =
        json!({"mcpServers": {"other": {"command": "x", "args": ["serve"]}}, "theme": "dark"});
    std::fs::write(&doc, serde_json::to_string_pretty(&theirs).unwrap() + "\n").unwrap();
    let request = servers_request(&root);

    let apply = devmap(
        &[
            "--json",
            "integrate",
            "antigravity",
            "--project-root",
            root_arg,
            "--servers-stdin",
        ],
        &request,
        &home,
    );
    assert_eq!(apply.status, Some(0), "{}", apply.stderr);
    let registered: Value = serde_json::from_slice(&std::fs::read(&doc).unwrap()).unwrap();
    assert!(
        registered["mcpServers"].get("devcouncil").is_some(),
        "{registered}"
    );
    let agent = root.join(".agents/agents/devcouncil/agent.md");
    std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
    std::fs::write(&agent, "keep\n").unwrap();
    let agents_receipt = root.join(".devcouncil-agents.json");
    std::fs::write(&agents_receipt, "{}\n").unwrap();

    let removed = devmap(
        &[
            "--json",
            "integrate",
            "antigravity",
            "--project-root",
            root_arg,
            "--servers-stdin",
            "--remove",
            "--only-path",
            doc.to_str().unwrap(),
        ],
        &request,
        &home,
    );

    assert_eq!(removed.status, Some(0), "{}", removed.stderr);
    let report: Value = serde_json::from_str(&removed.stdout).unwrap();
    assert!(
        report["notes"]
            .to_string()
            .contains(".devcouncil-agents.json"),
        "the remove note must name the agents receipt: {report}"
    );
    assert_eq!(std::fs::read_to_string(&agent).unwrap(), "keep\n");
    assert!(
        agents_receipt.is_file(),
        "--remove deleted the agents receipt"
    );
    let left: Value = serde_json::from_slice(&std::fs::read(&doc).unwrap()).unwrap();
    assert_eq!(left, theirs, "only our entries may go");

    // A document the tool will not rewrite stops the removal untouched.
    let jsonc = "// mine\n{\"mcpServers\":{\"devmap\":{\"command\":\"d\",\"args\":[\"mcp\"]}}}\n";
    std::fs::write(&doc, jsonc).unwrap();
    let refused = devmap(
        &[
            "--json",
            "integrate",
            "antigravity",
            "--project-root",
            root_arg,
            "--remove",
            "--only-path",
            doc.to_str().unwrap(),
        ],
        b"",
        &home,
    );
    assert_ne!(refused.status, Some(0));
    assert_eq!(std::fs::read_to_string(&doc).unwrap(), jsonc);
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}

/// A foreign `.codex-plugin/plugin.json` is kept, and that is not a clean
/// install: `--check` fails, the report says so, and `--dry-run --force`
/// names the backup it would make.
#[test]
fn a_kept_foreign_codex_manifest_fails_check_and_force_plans_a_backup() {
    let root = scratch("codex-foreign-root");
    let home = scratch("codex-foreign-home");
    let root_arg = root.to_str().unwrap();
    let run = |extra: &[&str]| {
        let mut args = vec!["--json", "integrate", "codex", "--project-root", root_arg];
        args.extend_from_slice(extra);
        devmap(&args, b"", &home)
    };
    let apply = run(&[]);
    assert_eq!(apply.status, Some(0), "{}", apply.stderr);
    let clean = run(&["--check"]);
    assert_eq!(clean.status, Some(0), "{}{}", clean.stdout, clean.stderr);

    let manifest = root.join(".codex-plugin/plugin.json");
    let theirs = "{\"name\":\"mine\"}\n";
    std::fs::write(&manifest, theirs).unwrap();
    let check = run(&["--check"]);
    assert_ne!(check.status, Some(0), "{}", check.stdout);
    let report: Value = serde_json::Deserializer::from_str(&check.stdout)
        .into_iter()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(report["check_ok"], json!(false), "{}", check.stdout);
    assert!(
        check.stdout.contains("not generated by DevMap"),
        "{}",
        check.stdout
    );
    assert_eq!(std::fs::read_to_string(&manifest).unwrap(), theirs);

    let plan = run(&["--dry-run", "--force"]);
    assert!(plan.stdout.contains("would back up"), "{}", plan.stdout);
    assert_eq!(std::fs::read_to_string(&manifest).unwrap(), theirs);
    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}

/// A skill of the user's own under `~/.gemini/antigravity/skills`, or one of
/// DevMap's they edited, is kept and reported. The other skills and the
/// caller's server are still installed, and the dry run says the same.
#[test]
fn a_kept_antigravity_user_skill_does_not_stop_the_other_assets() {
    let request = serde_json::to_vec(&json!({"servers": [{
        "name": "mine", "command": server_command(), "args": ["x"],
    }]}))
    .unwrap();
    let root = scratch("agy-kept-skill-root");
    for scope in ["user", "all"] {
        for edited in [false, true] {
            let home = scratch("agy-kept-skill-home");
            let run = |extra: &[&str]| {
                let mut args = vec!["--json", "integrate", "antigravity", "--servers-stdin"];
                args.extend(["--project-root", root.to_str().unwrap(), "--scope", scope]);
                args.extend_from_slice(extra);
                let run = devmap(&args, &request, &home);
                let report: Value = serde_json::Deserializer::from_str(&run.stdout)
                    .into_iter()
                    .next()
                    .unwrap()
                    .unwrap();
                (run, report)
            };
            let base = home.join(".gemini/antigravity");
            let skill = base.join("skills/devmap/SKILL.md");
            let other = base.join("skills/devmap-impact/SKILL.md");
            if edited {
                let (first, _) = run(&[]);
                assert_eq!(first.status, Some(0), "{}", first.stderr);
                std::fs::remove_file(&other).unwrap();
                std::fs::remove_file(home.join(".gemini/config/mcp_config.json")).unwrap();
            } else {
                std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
            }
            std::fs::write(&skill, "my own skill\n").unwrap();

            let (plan, planned) = run(&["--dry-run", "--force"]);
            assert_eq!(plan.status, Some(0), "{}", plan.stderr);
            assert!(!other.exists());
            let (apply, applied) = run(&["--force"]);
            assert_eq!(apply.status, Some(0), "{scope}: {}", apply.stderr);

            let kept = skill.canonicalize().unwrap().display().to_string();
            for report in [&planned, &applied] {
                assert_eq!(report["kept_foreign"], json!([kept]), "{scope}: {report}");
                assert_eq!(report["check_ok"], json!(false), "{scope}: {report}");
                assert!(
                    report["notes"].as_array().unwrap().iter().any(|note| {
                        let note = note.as_str().unwrap();
                        note.contains(&kept) && note.contains("was left unchanged")
                    }),
                    "{scope}: {report}"
                );
            }
            assert_eq!(planned["skills_differing"], applied["skills_differing"]);
            assert_eq!(std::fs::read_to_string(&skill).unwrap(), "my own skill\n");
            assert!(other.is_file(), "{scope}: the other skills are installed");
            let registered = if scope == "user" {
                home.join(".gemini/config/mcp_config.json")
            } else {
                root.join(".agents/mcp_config.json")
            };
            let document: Value =
                serde_json::from_str(&std::fs::read_to_string(registered).unwrap()).unwrap();
            for name in ["devmap", "mine"] {
                assert!(document["mcpServers"].get(name).is_some(), "{document}");
            }

            let (check, checked) = run(&["--check"]);
            assert_ne!(check.status, Some(0), "{scope}: {}", check.stdout);
            assert_eq!(checked["kept_foreign"], json!([kept]), "{checked}");
            assert_eq!(checked["skills_differing"], json!([]), "{checked}");
            std::fs::remove_dir_all(&home).ok();
        }
    }
    std::fs::remove_dir_all(&root).ok();
}

/// A `skills` directory linked to somewhere else is the user's own, too: nothing
/// is written through it, and the caller's server is still registered.
#[cfg(unix)]
#[test]
fn a_symlinked_antigravity_skills_directory_does_not_stop_the_servers() {
    let request = serde_json::to_vec(&json!({"servers": [{
        "name": "mine", "command": server_command(), "args": ["x"],
    }]}))
    .unwrap();
    let home = scratch("agy-linked-skills-home");
    let own = home.join("dotfiles/skills");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::create_dir_all(home.join(".gemini/antigravity")).unwrap();
    std::os::unix::fs::symlink(&own, home.join(".gemini/antigravity/skills")).unwrap();
    for extra in [Some("--dry-run"), None] {
        let mut args = vec!["--json", "integrate", "antigravity", "--scope", "user"];
        args.push("--servers-stdin");
        args.extend(extra);
        let run = devmap(&args, &request, &home);
        assert_eq!(run.status, Some(0), "{}", run.stderr);
        let report: Value = serde_json::from_str(&run.stdout).unwrap();
        assert_eq!(
            report["kept_foreign"].as_array().unwrap().len(),
            5,
            "{report}"
        );
        assert_eq!(report["check_ok"], json!(false), "{report}");
    }
    assert_eq!(std::fs::read_dir(&own).unwrap().count(), 0);
    let config = std::fs::read_to_string(home.join(".gemini/config/mcp_config.json")).unwrap();
    let document: Value = serde_json::from_str(&config).unwrap();
    assert!(document["mcpServers"].get("mine").is_some(), "{document}");
    std::fs::remove_dir_all(&home).ok();
}

/// A `--scope user` apply that fails after its first write names the files it
/// had already written. The held skill lock is what a dry run does not see.
#[test]
fn a_user_scope_apply_that_stops_part_way_lists_what_it_wrote() {
    let home = scratch("agy-part-way-home");
    let base = home.join(".gemini/antigravity");
    std::fs::create_dir_all(base.join(".devcouncil-skills.lock")).unwrap();
    let run = devmap(&["integrate", "antigravity", "--scope", "user"], b"", &home);
    assert_ne!(run.status, Some(0), "{}", run.stdout);
    assert!(run.stderr.contains("busy"), "{}", run.stderr);
    // Windows prints `\` where the paths joined here hold `/`.
    let slashes = |text: &str| text.replace('\\', "/");
    let list = run
        .stderr
        .split_once("already written: ")
        .map(|(_, list)| slashes(list))
        .unwrap_or_else(|| panic!("no list of written files: {}", run.stderr));
    for path in [
        home.join(".gemini/config/mcp_config.json"),
        base.join("sidecars/devmap/sidecar.json"),
    ] {
        assert!(path.is_file());
        let written = slashes(path.to_str().unwrap());
        assert!(list.contains(&written), "{}", run.stderr);
    }
    std::fs::remove_dir_all(&home).ok();
}

/// `--scope user --servers-only --servers-stdin` is the contract Waylode Connect
/// (`OV-INTEGRATE-01`) uses to register/remove user-level servers without
/// touching guides, skills, hooks, or DevMap's own entry, and without needing a
/// git repository or DevMap store.
#[test]
fn scope_user_servers_only_registers_and_removes_across_hosts_without_repo() {
    let home = scratch("user-servers-only-home");
    let waylode_cmd = if cfg!(windows) {
        r"C:\opt\waylode\bin\waylode-mcp"
    } else {
        "/opt/waylode/bin/waylode-mcp"
    };
    let request = serde_json::to_vec(&json!({"servers": [{
        "name": "waylode",
        "command": waylode_cmd,
        "args": [],
        "env": {"WAYLODE_MCP_NO_DEVMAP": "1"},
    }]}))
    .unwrap();

    // Seed an existing devmap entry in ~/.claude.json so we prove --servers-only
    // --remove leaves devmap untouched.
    let claude_path = home.join(".claude.json");
    std::fs::write(
        &claude_path,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "devmap": {"type": "stdio", "command": "/opt/bin/devmap", "args": ["mcp"]}
            }
        }))
        .unwrap()
            + "\n",
    )
    .unwrap();

    for (host, expected_path) in [
        ("claude", home.join(".claude.json")),
        ("cursor", home.join(".cursor/mcp.json")),
        ("codex", home.join(".codex/config.toml")),
        ("antigravity", home.join(".gemini/config/mcp_config.json")),
        ("opencode", home.join(".config/opencode/opencode.json")),
    ] {
        let apply = devmap(
            &[
                "--json",
                "integrate",
                host,
                "--scope",
                "user",
                "--servers-stdin",
                "--servers-only",
            ],
            &request,
            &home,
        );
        assert_eq!(apply.status, Some(0), "{host}: {}", apply.stderr);
        let report: Value = serde_json::from_str(&apply.stdout).unwrap();
        assert_eq!(report["scope"], "user", "{host}: {report}");
        assert_eq!(report["servers_only"], true, "{host}: {report}");
        assert!(report["guides"].as_array().unwrap().is_empty(), "{host}");
        assert!(
            report["global_mcp"].as_array().unwrap().is_empty(),
            "{host}"
        );
        assert!(
            report["project_mcp"].as_array().unwrap().is_empty(),
            "{host}"
        );
        assert!(report["hooks"].as_array().unwrap().is_empty(), "{host}");
        assert_eq!(report["servers"][0]["changed"], true, "{host}: {report}");
        assert!(
            expected_path.is_file(),
            "{host}: missing {}",
            expected_path.display()
        );

        let text = std::fs::read_to_string(&expected_path).unwrap();
        assert!(text.contains("waylode"), "{host}: {text}");
        assert!(text.contains("WAYLODE_MCP_NO_DEVMAP"), "{host}: {text}");
        if host != "claude" {
            assert!(
                !text.contains("devmap"),
                "{host}: must not write devmap: {text}"
            );
        }

        // `--check` passes once applied.
        let check = devmap(
            &[
                "--json",
                "integrate",
                host,
                "--scope",
                "user",
                "--servers-stdin",
                "--servers-only",
                "--check",
            ],
            &request,
            &home,
        );
        assert_eq!(
            check.status,
            Some(0),
            "{host} check: {}{}",
            check.stdout,
            check.stderr
        );

        // `--remove --servers-only` removes ONLY `waylode`.
        let remove = devmap(
            &[
                "--json",
                "integrate",
                host,
                "--scope",
                "user",
                "--servers-stdin",
                "--servers-only",
                "--remove",
                "--only-path",
                expected_path.to_str().unwrap(),
            ],
            &request,
            &home,
        );
        assert_eq!(remove.status, Some(0), "{host} remove: {}", remove.stderr);
        let rm_report: Value = serde_json::from_str(&remove.stdout).unwrap();
        assert_eq!(rm_report["scope"], "user", "{host}: {rm_report}");
        assert_eq!(rm_report["servers_only"], true, "{host}: {rm_report}");
        assert_eq!(
            rm_report["removed"][0]["servers"],
            json!(["waylode"]),
            "{host}: {rm_report}"
        );
        if host == "claude" {
            let after: Value =
                serde_json::from_str(&std::fs::read_to_string(&claude_path).unwrap()).unwrap();
            assert!(after["mcpServers"].get("devmap").is_some(), "{after}");
            assert!(after["mcpServers"].get("waylode").is_none(), "{after}");
        }
    }

    // Warp has no user-level config and must refuse cleanly.
    let warp_refused = devmap(
        &[
            "integrate",
            "warp",
            "--scope",
            "user",
            "--servers-stdin",
            "--servers-only",
        ],
        &request,
        &home,
    );
    assert_ne!(
        warp_refused.status,
        Some(0),
        "warp must refuse --scope user"
    );
    assert!(
        warp_refused
            .stderr
            .contains("no user-level MCP configuration"),
        "{}",
        warp_refused.stderr
    );

    std::fs::remove_dir_all(&home).ok();
}

/// `devmap integrate antigravity` now writes global
/// `~/.gemini/config/mcp_config.json` (unpinned) alongside repo-local
/// `.agents/mcp_config.json`, while `--scope project` leaves global untouched.
#[test]
fn antigravity_integrate_writes_global_mcp_and_scope_project_skips_it() {
    let home = scratch("agy-global-home");
    let root = scratch("agy-global-root");
    let root_arg = root.to_str().unwrap();

    // `--scope project` writes only repo-local `.agents/mcp_config.json`.
    let project_only = devmap(
        &[
            "--json",
            "integrate",
            "antigravity",
            "--scope",
            "project",
            "--project-root",
            root_arg,
        ],
        b"",
        &home,
    );
    assert_eq!(project_only.status, Some(0), "{}", project_only.stderr);
    assert!(root.join(".agents/mcp_config.json").is_file());
    assert!(
        !home.join(".gemini/config/mcp_config.json").exists(),
        "--scope project must not write global Antigravity config"
    );

    // Default `--scope all` also writes global `~/.gemini/config/mcp_config.json`.
    let full = devmap(
        &[
            "--json",
            "integrate",
            "antigravity",
            "--project-root",
            root_arg,
        ],
        b"",
        &home,
    );
    assert_eq!(full.status, Some(0), "{}", full.stderr);
    let global_path = home.join(".gemini/config/mcp_config.json");
    assert!(global_path.is_file(), "missing global Antigravity config");
    let global_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&global_path).unwrap()).unwrap();
    assert_eq!(
        global_doc["mcpServers"]["devmap"]["args"],
        json!(["mcp"]),
        "global Antigravity entry must be unpinned: {global_doc}"
    );

    std::fs::remove_dir_all(&root).ok();
    std::fs::remove_dir_all(&home).ok();
}
