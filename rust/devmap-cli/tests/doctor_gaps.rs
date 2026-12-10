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
        "tools: Read, Edit, Write, Grep, Glob\n",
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

#[test]
fn doctor_fail_on_warnings_exits_one_when_warning_active() {
    let home = scratch("fail-warn-home");
    let cwd = scratch("fail-warn-cwd");
    fs::create_dir_all(home.join(".devmap")).unwrap();

    // Default `devmap --json doctor` continues to exit 0 even with warnings.
    let default_out = Command::new(devmap_bin())
        .args(["--json", "doctor"])
        .current_dir(&cwd)
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("DEVMAP_HOME")
        .output()
        .expect("doctor runs");
    assert!(
        default_out.status.success(),
        "default doctor must exit 0: {}",
        String::from_utf8_lossy(&default_out.stderr)
    );

    // Opt-in `--fail-on-warnings` exits 1 while still emitting valid single-line JSON.
    let gated_out = Command::new(devmap_bin())
        .args(["--json", "doctor", "--fail-on-warnings"])
        .current_dir(&cwd)
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("DEVMAP_HOME")
        .output()
        .expect("doctor --fail-on-warnings runs");
    assert_eq!(
        gated_out.status.code(),
        Some(1),
        "expected exit 1 with active warnings"
    );
    let stdout = String::from_utf8_lossy(&gated_out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "stdout must stay single-line JSON: {stdout}"
    );
    let payload: Value = serde_json::from_str(lines[0]).expect("valid doctor json");
    assert!(
        !payload["stray_state_warning"].is_null(),
        "expected stray_state_warning: {payload}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn disabled_claude_plugin_produces_no_plugin_warning() {
    let home = scratch("home-disabled-plugin");
    let cwd = scratch("cwd-disabled-plugin");
    let plugin = home.join(".claude/plugins/cache/devmap-local/devmap/0.0.1");
    fs::create_dir_all(&plugin).unwrap();
    // Deliberately malformed and version-mismatched bundle, but explicitly disabled.
    fs::write(plugin.join("README.md"), "disabled").unwrap();
    record_install(&home, &plugin);
    fs::write(
        home.join(".claude/settings.json"),
        serde_json::json!({
            "enabledPlugins": {
                "devmap@devmap-local": false
            }
        })
        .to_string(),
    )
    .unwrap();

    let payload = doctor_with_home(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "disabled Claude plugin must produce no plugin_warning: {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn codex_trust_warning_is_separate_from_plugin_warning() {
    let home = scratch("home-codex-trust");
    let cwd = scratch("cwd-codex-trust");
    fs::create_dir_all(home.join(".codex")).unwrap();
    let missing_hooks = home.join("missing/hooks.json");
    fs::write(
        home.join(".codex/config.toml"),
        format!(
            "[hooks.trust]\n\"{}\" = true\n",
            missing_hooks.display().to_string().replace('\\', "/")
        ),
    )
    .unwrap();

    let payload = doctor_with_home(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "Codex hooks.trust must not pollute plugin_warning: {payload}"
    );
    let codex_warning = payload["codex_trust_warning"].as_str().unwrap_or("");
    assert!(
        codex_warning.contains("Codex hooks.trust"),
        "expected codex_trust_warning, got {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn home_devcouncil_with_non_codeintel_files_is_not_stray() {
    let home = scratch("home-devcouncil-valid");
    let cwd = scratch("cwd-devcouncil-valid");
    fs::create_dir_all(home.join(".devcouncil")).unwrap();
    fs::write(
        home.join(".devcouncil/config.yaml"),
        "gates:\n  verification_mode: off\n",
    )
    .unwrap();

    let payload = doctor_with_home(&home, &cwd);
    assert!(
        payload["stray_state_warning"].is_null(),
        "$HOME/.devcouncil with non-codeintel DevCouncil files must not warn: {payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn bash_and_non_code_agents_produce_no_agent_tools_warning() {
    let home = scratch("home-agents-bash-noncode");
    let cwd = scratch("cwd-agents-bash-noncode");
    let agents = home.join(".claude/agents");
    write_agent(
        &agents,
        "cli-worker",
        "tools: Read, Edit, Write, Grep, Glob, Bash\n",
    );
    write_agent(&agents, "web-researcher", "tools: WebFetch, WebSearch\n");

    let payload = doctor_with_home(&home, &cwd);
    assert!(
        payload["agent_tools_warning"].is_null(),
        "Bash and non-code agents must not trigger agent_tools_warning: {payload}"
    );
    assert_eq!(
        payload["agent_tool_gaps"],
        serde_json::json!([]),
        "{payload}"
    );
    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&cwd);
}

#[test]
fn doctor_handles_empty_skill_destinations_cleanly() {
    let home = scratch("empty-skills-home");
    let repo = scratch("empty-skills-repo");
    fs::write(
        repo.join(".devcouncil-skills.json"),
        r#"{"schema":1,"files":{}}"#,
    )
    .unwrap();

    let report = doctor_with_home(&home, &repo);
    let warning = report["skills_receipt_warning"]
        .as_str()
        .expect("expected clean warning when skill directories are absent");
    assert!(
        !warning.contains("Skill install limit"),
        "should not fail with destination-count error: {warning}"
    );
    assert!(
        warning.contains(".devcouncil-skills.json") && warning.contains("devmap skills install"),
        "unexpected warning: {warning}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn doctor_scans_sibling_claude_profiles_for_plugin_drift() {
    let home = scratch("sibling-profile-home");
    let repo = scratch("sibling-profile-repo");
    let sibling_cache = home.join(".claude-alt/plugins/cache/devmap-local/devmap/0.0.1");
    write_healthy_bundle(&sibling_cache);
    let sibling_plugins = home.join(".claude-alt/plugins");
    fs::create_dir_all(&sibling_plugins).unwrap();
    fs::write(
        sibling_plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"devmap@devmap-local": [
            {"scope": "user", "installPath": sibling_cache}
        ]}})
        .to_string(),
    )
    .unwrap();

    let report = doctor_with_home(&home, &repo);
    let warning = report["plugin_warning"]
        .as_str()
        .expect("expected plugin warning for drifted sibling profile");
    assert!(
        warning.contains(".claude-alt") && warning.contains("0.0.1"),
        "warning should identify sibling profile and stale version: {warning}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn doctor_detects_same_version_plugin_content_digest_drift() {
    let home = scratch("plugin-digest-home");
    let repo = scratch("plugin-digest-repo");
    let cache = home.join(".claude/plugins/cache/devmap-local/devmap");
    let active = cache.join(env!("CARGO_PKG_VERSION"));
    write_healthy_bundle(&active);
    let drifted_skill = active.join("skills/devmap-exploring/SKILL.md");
    fs::create_dir_all(drifted_skill.parent().unwrap()).unwrap();
    fs::write(&drifted_skill, "# tampered same-version skill\n").unwrap();
    record_install(&home, &active);

    let report = doctor_with_home(&home, &repo);
    let warning = report["plugin_warning"]
        .as_str()
        .expect("expected plugin warning for same-version content digest drift");
    assert!(
        warning.contains("content digest differs")
            && warning.contains("skills/devmap-exploring/SKILL.md"),
        "warning should report content digest drift: {warning}"
    );

    let _ = fs::remove_dir_all(&home);
    let _ = fs::remove_dir_all(&repo);
}
