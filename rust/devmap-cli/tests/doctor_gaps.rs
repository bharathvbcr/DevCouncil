//! Doctor classification and plugin/stray warnings (CLI-owned fields).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-doctor-{name}-{}-{}",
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

fn devmap_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn doctor_with_home(home: &Path, cwd: &Path) -> Value {
    let out = Command::new(devmap_bin())
        .args(["--json", "doctor"])
        .current_dir(cwd)
        .env("HOME", home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("DEVMAP_HOME")
        .output()
        .expect("doctor runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.lines().next().unwrap()).expect("doctor json")
}

/// Record `dir` as Claude Code's active Dev Map plugin install. Only the
/// version `installed_plugins.json` names is the one Claude Code loads.
fn record_install(home: &Path, dir: &Path) {
    let plugins = home.join(".claude/plugins");
    fs::create_dir_all(&plugins).unwrap();
    fs::write(
        plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"devmap@devmap-local": [
            {"scope": "user", "installPath": dir}
        ]}})
        .to_string(),
    )
    .unwrap();
}

/// An executable that is absolute on the platform under test: a drive-less
/// `/abs/devmap` is relative on Windows, and doctor rightly flags it there.
const ABS_DEVMAP: &str = if cfg!(windows) {
    "C:/abs/devmap"
} else {
    "/abs/devmap"
};

/// A well-formed bundle directory.
fn write_healthy_bundle(dir: &Path) {
    fs::create_dir_all(dir.join("hooks")).unwrap();
    fs::write(
        dir.join("hooks/hooks.json"),
        format!(
            r#"{{"hooks":{{"SessionEnd":[{{"hooks":[{{"type":"command","command":"{ABS_DEVMAP} hook session-end","timeout":3}}]}}]}}}}"#
        ),
    )
    .unwrap();
    fs::write(dir.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
}

/// Two versions in the cache, one of them active. The leftover used to read as
/// "installed plugin version 0.0.1 does not match binary" in every SessionStart
/// brief; it is housekeeping, not a fault, and only diagnostics mention it.
#[test]
fn a_leftover_cache_version_is_a_cleanup_note_not_a_plugin_warning() {
    let home = scratch("home-two-versions");
    let cwd = scratch("cwd-two-versions");
    let cache = home.join(".claude/plugins/cache/devmap-local/devmap");
    let active = cache.join(env!("CARGO_PKG_VERSION"));
    write_healthy_bundle(&active);
    write_healthy_bundle(&cache.join("0.0.1"));
    record_install(&home, &active);
    let payload = doctor_with_home(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "only the active install is checked: {payload}"
    );
    let note = payload["plugin_cleanup_note"].as_str().unwrap_or("");
    assert!(
        note.contains("version(s) 0.0.1 under"),
        "the leftover, and only it, is named for cleanup: {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

/// An install record that cannot be read is not a record that names nothing:
/// the version check did not run, and the warning says so.
#[test]
fn an_unreadable_install_record_is_reported_not_skipped() {
    let home = scratch("home-bad-record");
    let cwd = scratch("cwd-bad-record");
    write_healthy_bundle(&home.join(".claude/plugins/cache/devmap-local/devmap/0.0.1"));
    fs::write(
        home.join(".claude/plugins/installed_plugins.json"),
        "{not json",
    )
    .unwrap();
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["plugin_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("unchecked") && warning.contains("installed_plugins.json"),
        "an unreadable record must be named: {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn pinned_registrations_are_not_counted_as_global_duplicates() {
    let home = scratch("home-pin");
    let cwd = scratch("cwd-pin");
    fs::create_dir_all(home.join(".cursor")).unwrap();
    // One global (no --root) and one pinned project entry.
    fs::write(
        home.join(".cursor/mcp.json"),
        // Built, not formatted: a Windows path in a JSON literal is an
        // invalid escape, and an unparseable config registers nothing.
        serde_json::json!({"mcpServers": {"devmap": {
            "type": "stdio", "command": devmap_bin(), "args": ["mcp"]
        }}})
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(cwd.join(".cursor")).unwrap();
    fs::write(
        cwd.join(".cursor/mcp.json"),
        serde_json::json!({"mcpServers": {"devmap": {
            "type": "stdio",
            "command": devmap_bin(),
            "args": ["--root", cwd, "mcp"]
        }}})
        .to_string(),
    )
    .unwrap();
    let payload = doctor_with_home(&home, &cwd);
    let regs = &payload["mcp_registrations"];
    assert!(
        regs["pinned"].as_array().map(|a| a.len()).unwrap_or(0) >= 1,
        "{payload}"
    );
    // A single global must not warn.
    if regs["global"].as_array().map(|a| a.len()).unwrap_or(0) <= 1 {
        assert!(
            payload["duplicate_mcp_registration_warning"].is_null(),
            "one global + pinned must not warn: {payload}"
        );
    }
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn stray_devmap_dir_is_reported() {
    let home = scratch("home-stray");
    let cwd = scratch("cwd-stray");
    fs::create_dir_all(home.join(".devmap")).unwrap();
    // No store under it.
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["stray_state_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains(".devmap"),
        "expected .devmap stray warning, got {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn plugin_dir_missing_hooks_is_reported() {
    let home = scratch("home-plugin");
    let cwd = scratch("cwd-plugin");
    let plugin = home.join(".claude/plugins/cache/devmap-local/devmap/0.2.0");
    fs::create_dir_all(&plugin).unwrap();
    record_install(&home, &plugin);
    // Marketplace-only layout: no hooks/hooks.json, no .mcp.json.
    fs::write(plugin.join("README.md"), "stale").unwrap();
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["plugin_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("missing hooks") || warning.contains("malformed"),
        "expected plugin warning, got {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn plugin_version_mismatch_is_reported() {
    let home = scratch("home-ver");
    let cwd = scratch("cwd-ver");
    let plugin = home.join(".claude/plugins/cache/devmap-local/devmap/0.0.1");
    fs::create_dir_all(plugin.join("hooks")).unwrap();
    record_install(&home, &plugin);
    fs::write(
        plugin.join("hooks/hooks.json"),
        r#"{"hooks":{"SessionEnd":[{"hooks":[{"type":"command","command":"/abs/devmap hook session-end","timeout":3}]}]}}"#,
    )
    .unwrap();
    fs::write(plugin.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["plugin_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("does not match binary") || warning.contains("0.0.1"),
        "expected version mismatch, got {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

/// Whether `text` names `path`, whichever separators either side uses. The
/// tests build agent paths as `home.join(".claude/agents")`, which is mixed on
/// Windows, while the report prints the path it scanned with one separator.
fn names_path(text: &str, path: &Path) -> bool {
    let unify = |s: &str| s.replace('\\', "/");
    unify(text).contains(&unify(&path.display().to_string()))
}

fn write_agent(dir: &Path, name: &str, frontmatter: &str) -> PathBuf {
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(format!("{name}.md"));
    fs::write(
        &path,
        format!("---\nname: {name}\n{frontmatter}---\nDo the work.\n"),
    )
    .unwrap();
    path
}

/// An agent type with an explicit `tools:` allowlist is handed only what it
/// names, so a list without DevMap leaves every subagent of that type
/// navigating by grep. Reported from a real session: `code-editor` and
/// `code-reader` both had lists like these and neither could call
/// `devmap_search`.
#[test]
fn an_agent_whose_tool_list_excludes_devmap_is_named() {
    let home = scratch("home-agents");
    let cwd = scratch("cwd-agents");
    let user = write_agent(
        &home.join(".claude/agents"),
        "code-editor",
        "tools: Read, Edit, Write, Grep, Glob, Bash\n",
    );
    let project = write_agent(
        &cwd.join(".claude/agents"),
        "code-reader",
        "tools:\n  - Read\n  - Grep\n",
    );
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["agent_tools_warning"]
        .as_str()
        .unwrap_or_else(|| panic!("expected an agent tools warning, got {payload}"));
    for path in [&user, &project] {
        assert!(
            names_path(warning, path),
            "{} not named: {warning}",
            path.display()
        );
    }
    // The remedy is the exact entries to add, not a pointer to documentation.
    assert!(warning.contains("mcp__plugin_devmap_devmap"), "{warning}");
    let gaps = payload["agent_tool_gaps"].as_array().expect("gap list");
    assert_eq!(gaps.len(), 2, "{payload}");
    // `devmap paths` is the command the generated agent guide says to run
    // first, so it carries the same finding.
    let out = Command::new(devmap_bin())
        .args(["--json", "paths"])
        .current_dir(&cwd)
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("DEVMAP_HOME")
        .output()
        .expect("paths runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let paths: Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().next().unwrap())
            .expect("paths json");
    assert_eq!(
        paths["agent_tool_gaps"].as_array().map(Vec::len),
        Some(2),
        "{paths}"
    );
    assert!(
        paths["agent_tools_warning"]
            .as_str()
            .is_some_and(|w| names_path(w, &user)),
        "{paths}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

/// Lists that already reach DevMap — by one tool under any prefix it is served
/// under, or by a server-level grant — and agents with no list at all, which
/// inherit every tool, are not warned about.
#[test]
fn agents_that_can_reach_devmap_are_not_warned_about() {
    let home = scratch("home-agents-ok");
    let cwd = scratch("cwd-agents-ok");
    let agents = home.join(".claude/agents");
    write_agent(&agents, "inherits", "model: opus\n");
    write_agent(
        &agents,
        "server-grant",
        "tools: Read, mcp__plugin_devmap_devmap\n",
    );
    write_agent(
        &agents,
        "server-glob",
        "tools: [Read, \"mcp__devmap__*\"]\n",
    );
    write_agent(
        &agents,
        "one-tool",
        "tools: Read, Grep,\n  mcp__plugin_gitpulse_gitpulse__devmap_search\n",
    );
    write_agent(
        &agents,
        "one-tool-waylode",
        "tools: Read, Grep,\n  mcp__plugin_waylode_waylode__devmap_search\n",
    );
    let payload = doctor_with_home(&home, &cwd);
    assert!(payload["agent_tools_warning"].is_null(), "{payload}");
    assert_eq!(
        payload["agent_tool_gaps"],
        serde_json::json!([]),
        "{payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

/// Naming a gitpulse tool is not a DevMap grant, though the gitpulse plugin
/// serves `devmap_*` too. An agent that removes DevMap in `disallowedTools`
/// excluded it on purpose — a web researcher has no code to navigate — and the
/// remedy the warning prints says so, so following it clears the warning.
#[test]
fn a_gitpulse_grant_is_a_gap_and_a_devmap_denial_is_an_opt_out() {
    let home = scratch("home-agents-deny");
    let cwd = scratch("cwd-agents-deny");
    let agents = home.join(".claude/agents");
    let gitpulse_only = write_agent(
        &agents,
        "gitpulse-only",
        "tools: Read, mcp__plugin_gitpulse_gitpulse__gitpulse_insights\n",
    );
    let waylode_only = write_agent(
        &agents,
        "waylode-only",
        "tools: Read, mcp__plugin_waylode_waylode__waylode_insights\n",
    );
    let researcher = write_agent(&agents, "researcher", "tools: WebFetch, Read\n");
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["agent_tools_warning"].as_str().unwrap_or("");
    for path in [&gitpulse_only, &waylode_only, &researcher] {
        assert!(
            names_path(warning, path),
            "{} not named: {payload}",
            path.display()
        );
    }
    let opt_out = warning
        .split("add `")
        .nth(1)
        .and_then(|rest| rest.split('`').next())
        .unwrap_or_else(|| panic!("no opt-out line in {warning}"))
        .to_string();
    write_agent(
        &agents,
        "researcher",
        &format!("tools: WebFetch, Read\n{opt_out}\n"),
    );
    let payload = doctor_with_home(&home, &cwd);
    let warning = payload["agent_tools_warning"].as_str().unwrap_or("");
    assert!(
        !names_path(warning, &researcher),
        "the printed opt-out did not clear it: {opt_out} -> {payload}"
    );
    for path in [&gitpulse_only, &waylode_only] {
        assert!(names_path(warning, path), "{payload}");
    }
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

/// The skills receipt is per-workspace state: doctor says nothing when none was
/// written, nothing when the installed skills match this binary's, and names
/// the drift once a skill file is edited (`skills install --check`, read only).
#[test]
fn doctor_reports_skills_that_no_longer_match_the_receipt() {
    let home = scratch("skills-home");
    let cwd = scratch("skills-cwd");

    let before = doctor_with_home(&home, &cwd);
    assert!(
        before["skills_receipt_warning"].is_null(),
        "no receipt, nothing to disagree: {before}"
    );

    let install = Command::new(devmap_bin())
        .args(["skills", "install", "--destination", ".claude/skills"])
        .arg("--project-root")
        .arg(&cwd)
        .env("HOME", &home)
        .output()
        .expect("skills install runs");
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(cwd.join(".devcouncil-skills.json").is_file());
    let matching = doctor_with_home(&home, &cwd);
    assert!(
        matching["skills_receipt_warning"].is_null(),
        "freshly installed skills match: {matching}"
    );

    let skill = fs::read_dir(cwd.join(".claude/skills"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("SKILL.md");
    fs::write(&skill, "edited by hand\n").unwrap();
    let drifted = doctor_with_home(&home, &cwd);
    let warning = drifted["skills_receipt_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("missing or differ"),
        "an edited skill must be named: {drifted}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

/// A linked hooks directory is refused by the hook; doctor says so, with the
/// path and the remedy, instead of leaving it a silent skip.
#[cfg(unix)]
#[test]
fn doctor_reports_a_linked_hooks_directory() {
    let home = scratch("linked-hooks-home");
    let repo = scratch("linked-hooks-repo");
    let victim = repo.join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::create_dir_all(repo.join(".devcouncil/codeintel")).unwrap();
    let hooks = repo.join(".devcouncil/codeintel/hooks");
    let clean = doctor_with_home(&home, &repo);
    assert!(clean["hooks_marker_dir_warning"].is_null(), "{clean}");
    std::os::unix::fs::symlink(&victim, &hooks).unwrap();

    let report = doctor_with_home(&home, &repo);
    let warning = report["hooks_marker_dir_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("hooks") && warning.contains("are refused"),
        "{report}"
    );
    assert!(warning.contains("Remedy"), "{warning}");
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
}

#[cfg(unix)]
#[test]
fn doctor_reports_a_linked_hooks_directory_through_symlink() {
    let home = scratch("linked-sym-home");
    let repo = scratch("linked-sym-repo");
    let victim = repo.join("victim");
    fs::create_dir_all(&victim).unwrap();
    fs::create_dir_all(repo.join(".devcouncil/codeintel")).unwrap();
    let hooks = repo.join(".devcouncil/codeintel/hooks");
    std::os::unix::fs::symlink(&victim, &hooks).unwrap();

    let link = scratch("linked-sym-link");
    let _ = fs::remove_dir_all(&link);
    std::os::unix::fs::symlink(&repo, &link).unwrap();

    let report = doctor_with_home(&home, &link);
    let warning = report["hooks_marker_dir_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("hooks") && warning.contains("are refused"),
        "{report}"
    );
    let _ = fs::remove_file(&link);
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
}

fn run_json_with_root(home: &Path, cwd: &Path, root: &Path, subcmd: &str) -> Value {
    let out = Command::new(devmap_bin())
        .args(["--json", "--root"])
        .arg(root)
        .arg(subcmd)
        .current_dir(cwd)
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("DEVMAP_HOME")
        .output()
        .expect("devmap runs");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(stdout.lines().next().unwrap()).expect("valid json")
}

/// Running `devmap --root <repoA> doctor` or `paths` from `<repoB>` must scan
/// only `<repoA>`'s project MCP configs and ignore `<repoB>`.
#[test]
fn root_flag_isolates_project_mcp_and_binary_inventories_from_cwd() {
    let home = scratch("root-iso-home");
    let repo_a = scratch("root-iso-a");
    let repo_b = scratch("root-iso-b");

    let bin_a = if cfg!(windows) {
        "C:/repo-a-only/devmap"
    } else {
        "/repo-a-only/devmap"
    };
    let bin_b = if cfg!(windows) {
        "C:/repo-b-only/devmap"
    } else {
        "/repo-b-only/devmap"
    };

    fs::create_dir_all(repo_a.join(".cursor")).unwrap();
    fs::write(
        repo_a.join(".cursor/mcp.json"),
        serde_json::json!({"mcpServers": {"devmap": {
            "command": bin_a,
            "args": ["mcp"]
        }}})
        .to_string(),
    )
    .unwrap();

    fs::create_dir_all(repo_b.join(".cursor")).unwrap();
    fs::write(
        repo_b.join(".cursor/mcp.json"),
        serde_json::json!({"mcpServers": {"devmap": {
            "command": bin_b,
            "args": ["mcp"]
        }}})
        .to_string(),
    )
    .unwrap();
    // Plant a duplicate registration in repoB (project .mcp.json + embedded waylode)
    // to verify duplicate_mcp_registration_warning also ignores repoB.
    fs::write(
        repo_b.join(".mcp.json"),
        serde_json::json!({"mcpServers": {
            "devmap": {"command": bin_b, "args": ["mcp"]},
            "waylode": {"command": "waylode-mcp", "args": []}
        }})
        .to_string(),
    )
    .unwrap();

    let doctor = run_json_with_root(&home, &repo_b, &repo_a, "doctor");
    let doctor_bins = doctor["binaries"].to_string();
    assert!(
        doctor_bins.contains(bin_a),
        "doctor --root repoA must include repoA binary: {doctor}"
    );
    assert!(
        !doctor_bins.contains(bin_b),
        "doctor --root repoA must exclude repoB binary: {doctor}"
    );
    let doctor_regs = doctor["mcp_registrations"].to_string();
    assert!(
        names_path(&doctor_regs, &repo_a.join(".cursor/mcp.json")),
        "doctor --root repoA must include repoA mcp registration: {doctor}"
    );
    assert!(
        !names_path(&doctor_regs, &repo_b),
        "doctor --root repoA must exclude repoB mcp registrations: {doctor}"
    );
    assert!(
        doctor["duplicate_mcp_registration_warning"].is_null(),
        "repoB duplicate must not bleed into doctor --root repoA: {doctor}"
    );
    // Doctor remains read-only: no store or digest cache created in repoA.
    assert!(
        !repo_a.join(".devcouncil").exists(),
        "doctor must not create .devcouncil state in repoA"
    );

    let paths = run_json_with_root(&home, &repo_b, &repo_a, "paths");
    let paths_bins = paths["binaries"].to_string();
    assert!(
        paths_bins.contains(bin_a),
        "paths --root repoA must include repoA binary: {paths}"
    );
    assert!(
        !paths_bins.contains(bin_b),
        "paths --root repoA must exclude repoB binary: {paths}"
    );
    assert!(
        paths["duplicate_mcp_registration_warning"].is_null(),
        "repoB duplicate must not bleed into paths --root repoA: {paths}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo_a);
    let _ = fs::remove_dir_all(&repo_b);
}

/// Warp's bare-map `.devcouncil/integrations/warp-mcp.json` must appear in
/// `binaries`, `mcp_registrations`, and `host_command_defect_warning`.
#[test]
fn doctor_inspects_warp_mcp_config() {
    let home = scratch("warp-home");
    let repo = scratch("warp-repo");
    let other = scratch("warp-other");
    let warp_path = repo.join(".devcouncil/integrations/warp-mcp.json");
    fs::create_dir_all(warp_path.parent().unwrap()).unwrap();
    fs::write(
        &warp_path,
        serde_json::json!({
            "devmap": {
                "command": "./devmap",
                "args": ["mcp"]
            }
        })
        .to_string(),
    )
    .unwrap();

    let report = run_json_with_root(&home, &other, &repo, "doctor");
    let bins = report["binaries"].as_array().expect("binaries array");
    assert!(
        bins.iter().any(|row| {
            row["source"]
                .as_str()
                .is_some_and(|s| s.contains(".devcouncil/integrations/warp-mcp.json"))
        }),
        "warp-mcp.json must appear in binaries: {report}"
    );
    let globals = report["mcp_registrations"]["global"]
        .as_array()
        .expect("global registrations");
    assert!(
        globals.iter().any(|row| {
            row["host"] == "warp" && row["label"] == ".devcouncil/integrations/warp-mcp.json"
        }),
        "warp-mcp.json must appear in mcp_registrations.global with host=warp: {report}"
    );
    let defect = report["host_command_defect_warning"].as_str().unwrap_or("");
    assert!(
        names_path(defect, &warp_path) && defect.contains("devmap integrate warp"),
        "defective command in warp-mcp.json must trigger host_command_defect_warning: {report}"
    );

    // Invalid JSON in warp-mcp.json must be reported as unchecked, never clean.
    fs::write(&warp_path, "{ not valid json").unwrap();
    let bad_report = run_json_with_root(&home, &other, &repo, "doctor");
    let bad_defect = bad_report["host_command_defect_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        names_path(bad_defect, &warp_path) && bad_defect.contains("could not check"),
        "unparseable warp-mcp.json must be recorded in unchecked: {bad_report}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&other);
}

/// Defective `devmap` commands and invalid JSON in `.codex-plugin/hooks/hooks.json`
/// must trigger `host_command_defect_warning`, while a clean absolute path passes.
#[test]
fn doctor_inspects_codex_plugin_hooks() {
    let home = scratch("codex-hooks-home");
    let repo = scratch("codex-hooks-repo");
    let other = scratch("codex-hooks-other");
    let hooks_path = repo.join(".codex-plugin/hooks/hooks.json");
    fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();

    // Clean absolute path -> no defect warning.
    fs::write(
        &hooks_path,
        serde_json::json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{"type": "command", "command": format!("{ABS_DEVMAP} hook session-start")}]
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    let clean = run_json_with_root(&home, &other, &repo, "doctor");
    assert!(
        clean["host_command_defect_warning"].is_null(),
        "valid absolute path in codex hooks.json must be clean: {clean}"
    );

    // Defective relative command -> triggers warning.
    fs::write(
        &hooks_path,
        serde_json::json!({
            "hooks": {
                "SessionStart": [{
                    "hooks": [{"type": "command", "command": "./devmap hook session-start"}]
                }]
            }
        })
        .to_string(),
    )
    .unwrap();
    let defective = run_json_with_root(&home, &other, &repo, "doctor");
    let warning = defective["host_command_defect_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        names_path(warning, &hooks_path) && warning.contains("./devmap"),
        "defective codex hook command must be flagged: {defective}"
    );

    // Invalid JSON -> recorded as unchecked, not clean.
    fs::write(&hooks_path, "{ not json").unwrap();
    let invalid = run_json_with_root(&home, &other, &repo, "doctor");
    let unchecked = invalid["host_command_defect_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        names_path(unchecked, &hooks_path) && unchecked.contains("could not check"),
        "unparseable codex hooks.json must be unchecked: {invalid}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&other);
}

/// Defective `devmap` paths and unparseable content in OpenCode's
/// `opencode_devmap_plugin.mjs` (both `.devcouncil` and legacy `.devmap`)
/// must trigger `host_command_defect_warning`.
#[test]
fn doctor_inspects_opencode_plugin_spawn_sync() {
    let home = scratch("opencode-plugin-home");
    let repo = scratch("opencode-plugin-repo");
    let other = scratch("opencode-plugin-other");

    for state_dir in [".devcouncil", ".devmap"] {
        let plugin_path = repo
            .join(state_dir)
            .join("integrations")
            .join("opencode_devmap_plugin.mjs");
        fs::create_dir_all(plugin_path.parent().unwrap()).unwrap();

        // Clean absolute path -> no defect warning.
        fs::write(
            &plugin_path,
            format!(
                "import {{ spawnSync }} from \"node:child_process\";\n\
                 export const DevMapOpenCodeHook = async () => ({{\n\
                   \"tool.execute.after\": async () => {{\n\
                     spawnSync({exe}, [\"hook\", \"post-tool-use\"], {{}});\n\
                   }},\n\
                 }});\n",
                exe = serde_json::to_string(ABS_DEVMAP).unwrap()
            ),
        )
        .unwrap();
        let clean = run_json_with_root(&home, &other, &repo, "doctor");
        assert!(
            clean["host_command_defect_warning"].is_null(),
            "{state_dir}: clean opencode plugin must not warn: {clean}"
        );

        // Defective relative path -> triggers warning.
        fs::write(
            &plugin_path,
            "import { spawnSync } from \"node:child_process\";\n\
             spawnSync(\"./devmap\", [\"hook\", \"post-tool-use\"], {});\n",
        )
        .unwrap();
        let defective = run_json_with_root(&home, &other, &repo, "doctor");
        let warning = defective["host_command_defect_warning"]
            .as_str()
            .unwrap_or("");
        assert!(
            names_path(warning, &plugin_path) && warning.contains("./devmap"),
            "{state_dir}: defective opencode plugin must be flagged: {defective}"
        );

        // Unparseable / dynamic spawnSync -> recorded as unchecked, never clean.
        fs::write(
            &plugin_path,
            "import { spawnSync } from \"node:child_process\";\n\
             spawnSync(process.env.DEVMAP_BIN, [\"hook\", \"post-tool-use\"], {});\n",
        )
        .unwrap();
        let unparseable = run_json_with_root(&home, &other, &repo, "doctor");
        let unchecked = unparseable["host_command_defect_warning"]
            .as_str()
            .unwrap_or("");
        assert!(
            names_path(unchecked, &plugin_path) && unchecked.contains("could not check"),
            "{state_dir}: unparseable opencode plugin must be unchecked: {unparseable}"
        );

        let _ = fs::remove_file(&plugin_path);
    }

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&other);
}
