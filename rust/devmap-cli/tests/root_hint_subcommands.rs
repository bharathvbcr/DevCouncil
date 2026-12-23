//! `--root <subject>` must direct both store reads and filesystem reads/writes
//! to `<subject>` in every subcommand that accepts a repository root:
//! `manifest`, `integrate`, `export`, `html`, `freshness`, `skills install`,
//! `agents install`, and `map-html`.
//!
//! Invoking any of these from a sibling repository `caller` with
//! `--root <subject>` must leave `caller` untouched and write every artifact,
//! receipt, config, and freshness answer for `subject`. Omitting `--root` must
//! continue to honour explicit positional `path` and `--project-root`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{json, Value};

const DEVMAP: &str = env!("CARGO_BIN_EXE_devmap");

struct Fixture {
    base: PathBuf,
    subject: PathBuf,
    caller: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new(label: &str) -> Self {
        static SEQUENCE: AtomicU32 = AtomicU32::new(0);
        let base = std::env::temp_dir().join(format!(
            "devmap-root-hint-{label}-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&base);
        let subject = base.join("subject");
        let caller = base.join("caller");
        let home = base.join("home");
        std::fs::create_dir_all(&home).expect("mkdir home");

        init_repo(
            &subject,
            "src/subject_mod.rs",
            "pub fn subject_fn() -> u32 { 42 }\n",
            "subject initial commit",
        );
        init_repo(
            &caller,
            "src/caller_mod.rs",
            "pub fn caller_fn() -> u32 { 7 }\n",
            "caller initial commit",
        );

        Self {
            base,
            subject,
            caller,
            home,
        }
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(DEVMAP)
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .expect("run devmap")
    }

    fn run_in_with_stdin(&self, cwd: &Path, args: &[&str], stdin: &[u8]) -> Output {
        let mut child = Command::new(DEVMAP)
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn devmap");
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(stdin)
            .expect("write stdin");
        child.wait_with_output().expect("wait devmap")
    }

    fn build_subject(&self) {
        let out = self.run_in(&self.subject, &["--json", "build", "--progress", "never"]);
        assert!(
            out.status.success(),
            "build subject failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn assert_caller_untouched(&self, context: &str) {
        for forbidden in [
            ".devmap",
            ".mcp.json",
            ".claude",
            ".cursor",
            ".agents",
            ".devcouncil-skills.json",
            ".devcouncil-agents.json",
            "AGENTS.md",
            "CLAUDE.md",
        ] {
            assert!(
                !self.caller.join(forbidden).exists(),
                "{context}: caller unexpectedly gained {forbidden}"
            );
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn init_repo(dir: &Path, rel_file: &str, contents: &str, commit_msg: &str) {
    let file_path = dir.join(rel_file);
    std::fs::create_dir_all(file_path.parent().unwrap()).expect("mkdir src");
    std::fs::write(&file_path, contents).expect("write source");
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "test@example.com"],
        &["config", "user.name", "Test User"],
        &["add", "."],
        &["commit", "-q", "-m", commit_msg],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }
}

fn git_head(dir: &Path) -> String {
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("git rev-parse HEAD");
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn parse_json(out: &Output, context: &str) -> Value {
    assert!(
        out.status.success(),
        "{context} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout.lines().next().unwrap_or(&stdout);
    serde_json::from_str(first_line)
        .unwrap_or_else(|err| panic!("{context} did not emit JSON ({err}):\nstdout: {stdout}"))
}

fn assert_under(path_str: &str, expected_root: &Path, context: &str) {
    let canonical = expected_root
        .canonicalize()
        .expect("canonical expected root");
    let value = Path::new(path_str);
    assert!(
        value.starts_with(expected_root) || value.starts_with(&canonical),
        "{context}: {path_str} is not under {} (or {})",
        expected_root.display(),
        canonical.display()
    );
}

fn agents_payload() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "agents": [{
            "name": "devcouncil",
            "content": "---\nname: devcouncil\ndescription: d\n---\ndevcouncil\n",
        }],
        "rules": [{
            "name": "devcouncil",
            "content": "---\ndescription: d\ntrigger: always_on\n---\n# DevCouncil\n",
        }],
    }))
    .unwrap()
}

#[test]
fn root_flag_targets_subject_in_manifest_export_html_and_map_html() {
    let fx = Fixture::new("artifacts");
    fx.build_subject();
    let subject_str = fx.subject.to_str().unwrap();

    // 1. manifest
    let out = fx.run_in(&fx.caller, &["--root", subject_str, "--json", "manifest"]);
    let payload = parse_json(&out, "manifest --root subject");
    assert_under(
        payload["output"].as_str().expect("manifest output"),
        &fx.subject,
        "manifest output",
    );
    assert_under(
        payload["graph_output"]
            .as_str()
            .expect("manifest graph_output"),
        &fx.subject,
        "manifest graph_output",
    );
    assert!(devmap_extract::paths::repo_map_path(&fx.subject).is_file());
    assert!(devmap_extract::paths::code_graph_path(&fx.subject).is_file());
    fx.assert_caller_untouched("after manifest");

    // 2. export
    let out = fx.run_in(&fx.caller, &["--root", subject_str, "--json", "export"]);
    let payload = parse_json(&out, "export --root subject");
    assert_under(
        payload["output"].as_str().expect("export output"),
        &fx.subject,
        "export output",
    );
    assert!(devmap_extract::paths::state_dir(&fx.subject)
        .join("graph.graphml")
        .is_file());
    fx.assert_caller_untouched("after export");

    // 3. html
    let out = fx.run_in(&fx.caller, &["--root", subject_str, "--json", "html"]);
    let payload = parse_json(&out, "html --root subject");
    assert_under(
        payload["output"].as_str().expect("html output"),
        &fx.subject,
        "html output",
    );
    assert!(devmap_extract::paths::state_dir(&fx.subject)
        .join("graph.html")
        .is_file());
    fx.assert_caller_untouched("after html");

    // 4. map-html (default paths)
    let out = fx.run_in(&fx.caller, &["--root", subject_str, "--json", "map-html"]);
    let payload = parse_json(&out, "map-html --root subject");
    assert_under(
        payload["output"].as_str().expect("map-html output"),
        &fx.subject,
        "map-html output",
    );
    assert!(devmap_extract::paths::state_dir(&fx.subject)
        .join("map.html")
        .is_file());
    fx.assert_caller_untouched("after map-html default");

    // 4b. map-html with relative --output resolves against --root
    let out = fx.run_in(
        &fx.caller,
        &[
            "--root",
            subject_str,
            "--json",
            "map-html",
            "--output",
            ".devmap/custom-map.html",
        ],
    );
    let payload = parse_json(&out, "map-html --root subject --output rel");
    assert_under(
        payload["output"].as_str().expect("map-html custom output"),
        &fx.subject,
        "map-html relative output",
    );
    assert!(fx.subject.join(".devmap/custom-map.html").is_file());
    fx.assert_caller_untouched("after map-html relative output");
}

#[test]
fn root_flag_targets_subject_in_freshness_skills_agents_and_integrate() {
    let fx = Fixture::new("ops");
    fx.build_subject();
    let subject_str = fx.subject.to_str().unwrap();

    // 5. freshness
    let subject_head = git_head(&fx.subject);
    let caller_head = git_head(&fx.caller);
    assert_ne!(
        subject_head, caller_head,
        "fixture repos must have distinct HEADs"
    );

    let out = fx.run_in(&fx.caller, &["--root", subject_str, "--json", "freshness"]);
    let payload = parse_json(&out, "freshness --root subject");
    assert_eq!(
        payload["generated_head"].as_str(),
        Some(subject_head.as_str()),
        "freshness must report subject's HEAD, not caller's: {payload}"
    );
    fx.assert_caller_untouched("after freshness");

    // 6. skills install
    let out = fx.run_in(
        &fx.caller,
        &["--root", subject_str, "--json", "skills", "install"],
    );
    let payload = parse_json(&out, "skills install --root subject");
    assert_under(
        payload["receipt"].as_str().expect("skills receipt"),
        &fx.subject,
        "skills receipt",
    );
    assert!(fx.subject.join(".devcouncil-skills.json").is_file());
    assert!(fx.subject.join(".claude/skills").is_dir());
    fx.assert_caller_untouched("after skills install");

    // 7. agents install
    let out = fx.run_in_with_stdin(
        &fx.caller,
        &[
            "--root",
            subject_str,
            "--json",
            "agents",
            "install",
            "--agents-stdin",
        ],
        &agents_payload(),
    );
    let payload = parse_json(&out, "agents install --root subject");
    assert_under(
        payload["receipt"].as_str().expect("agents receipt"),
        &fx.subject,
        "agents receipt",
    );
    assert!(fx.subject.join(".devcouncil-agents.json").is_file());
    assert!(fx
        .subject
        .join(".agents/agents/devcouncil/agent.md")
        .is_file());
    fx.assert_caller_untouched("after agents install");

    // 8. integrate (project scope)
    let out = fx.run_in(
        &fx.caller,
        &[
            "--root",
            subject_str,
            "--json",
            "integrate",
            "claude",
            "--scope",
            "project",
        ],
    );
    let payload = parse_json(&out, "integrate claude --scope project --root subject");
    let project_mcp = payload["project_mcp"]
        .as_array()
        .expect("project_mcp array");
    assert!(
        !project_mcp.is_empty(),
        "expected project_mcp entry: {payload}"
    );
    for entry in project_mcp {
        assert_under(
            entry["path"].as_str().expect("project_mcp path"),
            &fx.subject,
            "integrate project_mcp path",
        );
    }
    assert!(fx.subject.join(".mcp.json").is_file());
    fx.assert_caller_untouched("after integrate");

    // 8b. integrate --remove with --root subject
    let mcp_path = fx.subject.join(".mcp.json");
    let out = fx.run_in(
        &fx.caller,
        &[
            "--root",
            subject_str,
            "--json",
            "integrate",
            "claude",
            "--scope",
            "project",
            "--remove",
            "--only-path",
            mcp_path.to_str().unwrap(),
        ],
    );
    let payload = parse_json(&out, "integrate --remove --root subject");
    assert_eq!(payload["check_ok"], true, "{payload}");
    fx.assert_caller_untouched("after integrate --remove");
}

#[test]
fn positional_path_and_project_root_still_work_without_root_flag() {
    let fx = Fixture::new("fallback");
    fx.build_subject();
    let subject_str = fx.subject.to_str().unwrap();

    // Positional path: manifest, export, html, map-html, freshness
    let out = fx.run_in(&fx.caller, &["--json", "manifest", subject_str]);
    let payload = parse_json(&out, "manifest <subject>");
    assert_under(
        payload["output"].as_str().unwrap(),
        &fx.subject,
        "positional manifest",
    );

    let out = fx.run_in(&fx.caller, &["--json", "export", subject_str]);
    let payload = parse_json(&out, "export <subject>");
    assert_under(
        payload["output"].as_str().unwrap(),
        &fx.subject,
        "positional export",
    );

    let out = fx.run_in(&fx.caller, &["--json", "html", subject_str]);
    let payload = parse_json(&out, "html <subject>");
    assert_under(
        payload["output"].as_str().unwrap(),
        &fx.subject,
        "positional html",
    );

    let out = fx.run_in(&fx.caller, &["--json", "map-html", subject_str]);
    let payload = parse_json(&out, "map-html <subject>");
    assert_under(
        payload["output"].as_str().unwrap(),
        &fx.subject,
        "positional map-html",
    );

    let subject_head = git_head(&fx.subject);
    let out = fx.run_in(&fx.caller, &["--json", "freshness", subject_str]);
    let payload = parse_json(&out, "freshness <subject>");
    assert_eq!(
        payload["generated_head"].as_str(),
        Some(subject_head.as_str())
    );

    // --project-root: skills install, agents install, integrate
    let out = fx.run_in(
        &fx.caller,
        &["--json", "skills", "install", "--project-root", subject_str],
    );
    let payload = parse_json(&out, "skills install --project-root <subject>");
    assert_under(
        payload["receipt"].as_str().unwrap(),
        &fx.subject,
        "project-root skills",
    );

    let out = fx.run_in_with_stdin(
        &fx.caller,
        &[
            "--json",
            "agents",
            "install",
            "--project-root",
            subject_str,
            "--agents-stdin",
        ],
        &agents_payload(),
    );
    let payload = parse_json(&out, "agents install --project-root <subject>");
    assert_under(
        payload["receipt"].as_str().unwrap(),
        &fx.subject,
        "project-root agents",
    );

    let out = fx.run_in(
        &fx.caller,
        &[
            "--json",
            "integrate",
            "claude",
            "--scope",
            "project",
            "--project-root",
            subject_str,
        ],
    );
    let payload = parse_json(&out, "integrate --project-root <subject>");
    for entry in payload["project_mcp"].as_array().unwrap() {
        assert_under(
            entry["path"].as_str().unwrap(),
            &fx.subject,
            "project-root integrate",
        );
    }

    fx.assert_caller_untouched("after fallback positional and --project-root");
}

#[test]
fn skills_install_rejects_nonexistent_project_root_via_validate_root() {
    let fx = Fixture::new("missing-skills-root");
    let missing = fx.base.join("does-not-exist");
    for extra in [&[][..], &["--dry-run"][..]] {
        let mut args = vec![
            "--json",
            "skills",
            "install",
            "--project-root",
            missing.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let out = fx.run_in(&fx.caller, &args);
        assert!(
            !out.status.success(),
            "skills install {extra:?} with nonexistent --project-root must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stderr.contains("does-not-exist") || stdout.contains("does-not-exist"),
            "refusal must name missing --project-root: stdout={stdout} stderr={stderr}"
        );
        assert!(
            !missing.exists(),
            "nonexistent --project-root must not be created"
        );
    }
}

#[test]
fn integrate_user_scope_ignores_project_root_even_with_root_flag() {
    let fx = Fixture::new("user-scope");
    let subject_str = fx.subject.to_str().unwrap();
    let out = fx.run_in(
        &fx.caller,
        &[
            "--root",
            subject_str,
            "--json",
            "integrate",
            "claude",
            "--scope",
            "user",
        ],
    );
    let payload = parse_json(&out, "integrate --scope user --root subject");
    assert!(
        payload["project_mcp"]
            .as_array()
            .is_none_or(|a| a.is_empty()),
        "user scope must not write project_mcp: {payload}"
    );
    assert!(!fx.subject.join(".mcp.json").exists());
    fx.assert_caller_untouched("after user-scope integrate");
}
