//! End-to-end tests for `devmap migrate claude-plugin`, `integrate claude --check`,
//! and `devmap doctor` alignment when migrating from project-scope Claude Code
//! wiring to the enabled DevMap Claude plugin.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-cli-migrate-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn run_in(cwd: &Path, args: &[&str], home: &Path) -> Output {
    Command::new(devmap())
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("DEVMAP_HOME")
        .env_remove("CLAUDE_CONFIG_DIR")
        .output()
        .unwrap_or_else(|e| panic!("devmap {args:?}: {e}"))
}

fn one_json(output: &Output, what: &str) -> Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout.lines().next().unwrap_or_else(|| {
        panic!(
            "{what}: empty stdout\nstderr={}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    serde_json::from_str(line).unwrap_or_else(|e| panic!("{what}: {e}: {line}"))
}

fn install_plugin_with_skills(home: &Path, version: &str, enabled: bool) -> PathBuf {
    let plugins = home.join(".claude").join("plugins");
    let dir = plugins
        .join("cache")
        .join("devmap-local")
        .join("devmap")
        .join(version);
    fs::create_dir_all(dir.join("skills")).unwrap();
    fs::write(
        dir.join(".mcp.json"),
        json!({
            "mcpServers": {
                "devmap": {
                    "type": "stdio",
                    "command": "devmap",
                    "args": ["mcp"]
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    for skill in [
        "devmap",
        "devmap-exploring",
        "devmap-debugging",
        "devmap-impact",
        "devmap-refactoring",
    ] {
        let skill_dir = dir.join("skills").join(skill);
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(skill_dir.join("SKILL.md"), format!("# {skill}\n")).unwrap();
    }
    fs::write(
        plugins.join("installed_plugins.json"),
        json!({
            "version": 2,
            "plugins": {
                "devmap@devmap-local": [
                    {"scope": "user", "installPath": dir, "version": version}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        home.join(".claude").join("settings.json"),
        json!({"enabledPlugins": {"devmap@devmap-local": enabled}}).to_string(),
    )
    .unwrap();
    dir
}

/// Set up a repository that ran `devmap integrate claude` before adopting the
/// plugin (creating a `--root`-pinned `.mcp.json` entry and 5 receipt-tracked
/// `.claude/skills/` files), plus a non-devmap server in `.mcp.json` and a
/// `.cursor/skills/` copy to verify non-Claude assets are untouched.
fn setup_pre_plugin_repo(home: &Path, repo: &Path) {
    let out = run_in(
        repo,
        &[
            "--json",
            "integrate",
            "claude",
            "--project-root",
            repo.to_str().unwrap(),
        ],
        home,
    );
    assert!(
        out.status.success(),
        "initial integrate claude failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Add a non-devmap MCP server to `.mcp.json` to ensure it is preserved.
    let mcp_path = repo.join(".mcp.json");
    let mut doc: Value = serde_json::from_str(&fs::read_to_string(&mcp_path).unwrap()).unwrap();
    doc["mcpServers"]["devcouncil"] = json!({
        "type": "stdio",
        "command": "/usr/local/bin/devcouncil",
        "args": ["mcp"]
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&doc).unwrap()).unwrap();

    // Also install Cursor skills into the same receipt to ensure receipt pruning
    // leaves non-Claude entries intact.
    let out = run_in(
        repo,
        &[
            "--json",
            "skills",
            "install",
            "--project-root",
            repo.to_str().unwrap(),
            "--destination",
            ".cursor/skills",
        ],
        home,
    );
    assert!(
        out.status.success(),
        "cursor skills install failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn dry_run_and_default_mode_report_without_modifying_disk() {
    let home = scratch("dry-home");
    let repo = scratch("dry-repo");
    setup_pre_plugin_repo(&home, &repo);
    install_plugin_with_skills(&home, "0.2.5", true);

    let mcp_before = fs::read_to_string(repo.join(".mcp.json")).unwrap();
    let receipt_before = fs::read_to_string(repo.join(".devcouncil-skills.json")).unwrap();

    // Default mode (no --dry-run or --apply) and explicit --dry-run must both be read-only.
    for extra in [&[][..], &["--dry-run"][..]] {
        let mut args = vec![
            "--json",
            "migrate",
            "claude-plugin",
            "--project-root",
            repo.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        let out = run_in(&repo, &args, &home);
        assert!(
            out.status.success(),
            "migrate {extra:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let payload = one_json(&out, "migrate dry-run");
        assert_eq!(payload["mode"], "dry-run");
        assert!(payload["backup_dir"].is_null());
        // `integrate claude` before plugin adoption writes both `~/.claude.json`
        // and `<repo>/.mcp.json`, so dry-run reports both owned MCP entries.
        assert_eq!(payload["retired_mcp"].as_array().unwrap().len(), 2);
        assert!(payload["retired_mcp"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["removed"] == false));
        assert_eq!(payload["retired_skills"].as_array().unwrap().len(), 5);
        assert!(payload["retired_skills"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["removed"] == false));
        assert_eq!(payload["receipt_updated"], false);
    }

    assert_eq!(
        fs::read_to_string(repo.join(".mcp.json")).unwrap(),
        mcp_before
    );
    assert_eq!(
        fs::read_to_string(repo.join(".devcouncil-skills.json")).unwrap(),
        receipt_before
    );
    assert!(
        !repo.join(".devcouncil/backups").exists(),
        "dry-run must not create .devcouncil/backups"
    );
}

#[test]
fn apply_backs_up_retires_duplicates_and_aligns_check_and_doctor() {
    let home = scratch("apply-home");
    let repo = scratch("apply-repo");
    setup_pre_plugin_repo(&home, &repo);
    // Also add an unpinned user-scope `~/.claude.json` entry.
    let user_claude = home.join(".claude.json");
    fs::write(
        &user_claude,
        json!({
            "mcpServers": {
                "devmap": {"type": "stdio", "command": "devmap", "args": ["mcp"]},
                "other": {"type": "stdio", "command": "other-mcp", "args": []}
            }
        })
        .to_string(),
    )
    .unwrap();
    install_plugin_with_skills(&home, "0.2.5", true);

    // Before migration: `integrate claude --check` must fail and point to migrate claude-plugin.
    let check_before = run_in(
        &repo,
        &[
            "--json",
            "integrate",
            "claude",
            "--check",
            "--project-root",
            repo.to_str().unwrap(),
        ],
        &home,
    );
    assert!(
        !check_before.status.success(),
        "integrate claude --check must fail before migration"
    );
    let check_json = one_json(&check_before, "integrate check before");
    assert_eq!(check_json["check_ok"], false);
    assert_eq!(
        check_json["skills_needs_attention"]
            .as_array()
            .unwrap()
            .len(),
        5
    );
    let project_mcp = check_json["project_mcp"].as_array().unwrap();
    assert!(
        project_mcp.iter().any(|m| m["needs_attention"] == true),
        "project_mcp should flag needs_attention: {check_json}"
    );
    let check_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&check_before.stdout),
        String::from_utf8_lossy(&check_before.stderr)
    );
    assert!(
        check_combined.contains("migrate claude-plugin"),
        "output should point to migrate claude-plugin: {check_combined}"
    );

    // Before migration: `devmap doctor --json` must report both duplicate MCP and duplicate skills.
    let doc_before = run_in(
        &repo,
        &["--json", "--root", repo.to_str().unwrap(), "doctor"],
        &home,
    );
    assert!(doc_before.status.success());
    let doc_json_before = one_json(&doc_before, "doctor before");
    assert!(
        doc_json_before["duplicate_mcp_registration_warning"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "doctor must warn on duplicate MCP before migration: {doc_json_before}"
    );
    assert!(
        doc_json_before["duplicate_claude_skills_warning"]
            .as_str()
            .is_some_and(|s| s.contains("5 project skill file(s)")),
        "doctor must warn on duplicate Claude skills before migration: {doc_json_before}"
    );

    let mcp_original = fs::read(repo.join(".mcp.json")).unwrap();
    let user_original = fs::read(&user_claude).unwrap();
    let receipt_original = fs::read(repo.join(".devcouncil-skills.json")).unwrap();

    // Run `devmap migrate claude-plugin --apply`.
    let apply_out = run_in(
        &repo,
        &[
            "--json",
            "migrate",
            "claude-plugin",
            "--project-root",
            repo.to_str().unwrap(),
            "--apply",
        ],
        &home,
    );
    assert!(
        apply_out.status.success(),
        "migrate --apply failed: {}",
        String::from_utf8_lossy(&apply_out.stderr)
    );
    let report = one_json(&apply_out, "migrate apply");
    assert_eq!(report["mode"], "apply");
    assert_eq!(report["ok"], true);
    assert_eq!(report["receipt_updated"], true);
    assert_eq!(report["retired_mcp"].as_array().unwrap().len(), 2);
    assert_eq!(report["retired_skills"].as_array().unwrap().len(), 5);
    assert!(report["manual_followups"].as_array().unwrap().is_empty());

    // Verify backup directory and contents.
    let backup_dir = PathBuf::from(report["backup_dir"].as_str().unwrap());
    assert!(backup_dir.is_dir(), "backup dir must exist: {backup_dir:?}");
    let backups = report["backups"].as_object().unwrap();
    assert!(
        backups.len() >= 8,
        "expected backups for .mcp.json, ~/.claude.json, receipt, and 5 skills: {backups:?}"
    );
    let canonical_repo = repo.canonicalize().unwrap();
    let mcp_backup = backups
        .get(&canonical_repo.join(".mcp.json").display().to_string())
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(fs::read(mcp_backup).unwrap(), mcp_original);
    let user_backup = backups
        .get(&user_claude.display().to_string())
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(fs::read(user_backup).unwrap(), user_original);
    let receipt_backup = backups
        .get(
            &canonical_repo
                .join(".devcouncil-skills.json")
                .display()
                .to_string(),
        )
        .unwrap()
        .as_str()
        .unwrap();
    assert_eq!(fs::read(receipt_backup).unwrap(), receipt_original);

    // Verify `.mcp.json` removed `devmap` and preserved `devcouncil`.
    let mcp_after: Value =
        serde_json::from_str(&fs::read_to_string(repo.join(".mcp.json")).unwrap()).unwrap();
    assert!(mcp_after["mcpServers"].get("devmap").is_none());
    assert!(mcp_after["mcpServers"].get("devcouncil").is_some());

    // Verify `~/.claude.json` removed `devmap` and preserved `other`.
    let user_after: Value =
        serde_json::from_str(&fs::read_to_string(&user_claude).unwrap()).unwrap();
    assert!(user_after["mcpServers"].get("devmap").is_none());
    assert!(user_after["mcpServers"].get("other").is_some());

    // Verify all 5 `.claude/skills/*/SKILL.md` are gone, while `.cursor/skills/` and
    // their receipt entries remain intact.
    for skill in [
        "devmap",
        "devmap-exploring",
        "devmap-debugging",
        "devmap-impact",
        "devmap-refactoring",
    ] {
        assert!(!repo
            .join(".claude/skills")
            .join(skill)
            .join("SKILL.md")
            .exists());
        assert!(repo
            .join(".cursor/skills")
            .join(skill)
            .join("SKILL.md")
            .is_file());
    }
    let receipt_after: Value =
        serde_json::from_str(&fs::read_to_string(repo.join(".devcouncil-skills.json")).unwrap())
            .unwrap();
    let files = receipt_after["files"].as_object().unwrap();
    assert!(!files.keys().any(|k| k.starts_with(".claude/skills/")));
    assert_eq!(
        files
            .keys()
            .filter(|k| k.starts_with(".cursor/skills/"))
            .count(),
        5
    );

    // Post-migration verification: `integrate claude --check` exits 0 and `doctor`
    // has zero duplicate warnings.
    let check_after = run_in(
        &repo,
        &[
            "--json",
            "integrate",
            "claude",
            "--check",
            "--project-root",
            repo.to_str().unwrap(),
        ],
        &home,
    );
    assert!(
        check_after.status.success(),
        "integrate claude --check should pass after migration: stderr={}",
        String::from_utf8_lossy(&check_after.stderr)
    );
    let check_after_json = one_json(&check_after, "integrate check after");
    assert_eq!(check_after_json["check_ok"], true);

    let doc_after = run_in(
        &repo,
        &["--json", "--root", repo.to_str().unwrap(), "doctor"],
        &home,
    );
    assert!(doc_after.status.success());
    let doc_json_after = one_json(&doc_after, "doctor after");
    assert!(
        doc_json_after["duplicate_mcp_registration_warning"].is_null(),
        "expected no duplicate MCP warning after migration: {doc_json_after}"
    );
    assert!(
        doc_json_after["duplicate_claude_skills_warning"].is_null(),
        "expected no duplicate skills warning after migration: {doc_json_after}"
    );
}

#[test]
fn refuses_when_plugin_is_absent_or_disabled() {
    for (name, install_disabled) in [("absent", false), ("disabled", true)] {
        let home = scratch(&format!("refuse-home-{name}"));
        let repo = scratch(&format!("refuse-repo-{name}"));
        setup_pre_plugin_repo(&home, &repo);
        if install_disabled {
            install_plugin_with_skills(&home, "0.2.5", false);
        }
        let mcp_before = fs::read_to_string(repo.join(".mcp.json")).unwrap();

        let out = run_in(
            &repo,
            &[
                "--json",
                "migrate",
                "claude-plugin",
                "--project-root",
                repo.to_str().unwrap(),
                "--apply",
            ],
            &home,
        );
        assert!(
            !out.status.success(),
            "migrate --apply must refuse when plugin is {name}"
        );
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            combined.contains("not installed and enabled"),
            "expected clear error for {name}: {combined}"
        );
        assert_eq!(
            fs::read_to_string(repo.join(".mcp.json")).unwrap(),
            mcp_before,
            "refusal must not modify .mcp.json"
        );
        assert!(!repo.join(".devcouncil/backups").exists());
    }
}

#[test]
fn preserves_custom_db_pin_cross_repo_root_pin_and_modified_skills() {
    let home = scratch("preserve-home");
    let repo = scratch("preserve-repo");
    let other_repo = scratch("preserve-other");
    setup_pre_plugin_repo(&home, &repo);
    install_plugin_with_skills(&home, "0.2.5", true);

    // 1. Replace `.mcp.json` entry with a custom `--db` pin.
    let mcp_path = repo.join(".mcp.json");
    let db_doc = json!({
        "mcpServers": {
            "devmap": {
                "type": "stdio",
                "command": "devmap",
                "args": ["--db", "/tmp/custom.sqlite", "mcp"]
            }
        }
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&db_doc).unwrap()).unwrap();

    // 2. Locally modify one of the 5 `.claude/skills/` files.
    let modified_skill = repo.join(".claude/skills/devmap-exploring/SKILL.md");
    let modified_content = "# Locally customized exploring skill\n";
    fs::write(&modified_skill, modified_content).unwrap();

    // Remove `~/.claude.json` so this test isolates project-scope MCP pin preservation.
    let _ = fs::remove_file(home.join(".claude.json"));

    let out = run_in(
        &repo,
        &[
            "--json",
            "migrate",
            "claude-plugin",
            "--project-root",
            repo.to_str().unwrap(),
            "--apply",
        ],
        &home,
    );
    assert!(
        out.status.success(),
        "migrate --apply failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = one_json(&out, "migrate preserve");
    assert_eq!(report["retired_mcp"].as_array().unwrap().len(), 0);
    assert_eq!(report["retired_skills"].as_array().unwrap().len(), 4);
    let followups = report["manual_followups"].as_array().unwrap();
    assert_eq!(followups.len(), 2, "expected 2 manual followups: {report}");
    assert!(followups
        .iter()
        .any(|f| f["kind"] == "mcp" && f["reason"].as_str().unwrap().contains("--db")));
    assert!(followups
        .iter()
        .any(|f| f["kind"] == "skill" && f["path"].as_str().unwrap().contains("devmap-exploring")));

    // Custom `--db` pin and locally modified skill must remain untouched on disk.
    let mcp_after: Value = serde_json::from_str(&fs::read_to_string(&mcp_path).unwrap()).unwrap();
    assert_eq!(mcp_after, db_doc);
    assert_eq!(
        fs::read_to_string(&modified_skill).unwrap(),
        modified_content
    );

    // 3. Also verify a cross-repo `--root` pin is preserved as a manual follow-up.
    let cross_doc = json!({
        "mcpServers": {
            "devmap": {
                "type": "stdio",
                "command": "devmap",
                "args": ["--root", other_repo.to_str().unwrap(), "mcp"]
            }
        }
    });
    fs::write(&mcp_path, serde_json::to_string_pretty(&cross_doc).unwrap()).unwrap();

    let out2 = run_in(
        &repo,
        &[
            "--json",
            "migrate",
            "claude-plugin",
            "--project-root",
            repo.to_str().unwrap(),
            "--apply",
        ],
        &home,
    );
    assert!(out2.status.success());
    let report2 = one_json(&out2, "migrate cross-repo");
    assert_eq!(report2["retired_mcp"].as_array().unwrap().len(), 0);
    assert!(report2["manual_followups"]
        .as_array()
        .unwrap()
        .iter()
        .any(|f| f["kind"] == "mcp" && f["reason"].as_str().unwrap().contains("cross-repo")));
    let mcp_after2: Value = serde_json::from_str(&fs::read_to_string(&mcp_path).unwrap()).unwrap();
    assert_eq!(mcp_after2, cross_doc);
}

#[cfg(unix)]
#[test]
fn refuses_symlinked_backup_directory() {
    use std::os::unix::fs::symlink;

    let home = scratch("symlink-home");
    let repo = scratch("symlink-repo");
    let outside = scratch("symlink-outside");
    setup_pre_plugin_repo(&home, &repo);
    install_plugin_with_skills(&home, "0.2.5", true);

    fs::create_dir_all(repo.join(".devcouncil")).unwrap();
    symlink(&outside, repo.join(".devcouncil/backups")).unwrap();

    let out = run_in(
        &repo,
        &[
            "--json",
            "migrate",
            "claude-plugin",
            "--project-root",
            repo.to_str().unwrap(),
            "--apply",
        ],
        &home,
    );
    assert!(
        !out.status.success(),
        "migrate --apply must refuse symlinked .devcouncil/backups"
    );
    assert!(
        fs::read_dir(&outside).unwrap().next().is_none(),
        "no backup files may be written through a symlink"
    );
}
