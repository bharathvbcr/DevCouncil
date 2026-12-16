//! Doctor / paths / build refusals for shared MCP registration and unsafe roots.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Whether `text` names `path` in a spelling the platform gives it: as
/// written, or canonical. Windows canonicalises to a `\\?\` verbatim path
/// with long names where the temp dir used 8.3 short ones (`RUNNER~1`), and
/// macOS to `/private/var` for `/var`; every one is the same directory.
/// Windows also accepts either separator, so a report that joined a
/// `/`-spelled relative path onto a native one (`.gemini/config/plugins\gitpulse`)
/// still names the file the test spelled with `/` throughout.
fn names(text: &str, path: &std::path::Path) -> bool {
    if contains_path(text, &path.display().to_string()) {
        return true;
    }
    // The path may name a file that was deliberately not written, so resolve
    // the nearest existing ancestor and re-append the rest. On Windows the
    // report carries the long `\\?\` form where the test holds a short 8.3 one.
    let canonical = path.canonicalize().or_else(|_| {
        let parent = path.parent().ok_or(std::io::ErrorKind::NotFound)?;
        let name = path.file_name().ok_or(std::io::ErrorKind::NotFound)?;
        parent.canonicalize().map(|p| p.join(name))
    });
    let Ok(canonical) = canonical else {
        return false;
    };
    let shown = canonical.display().to_string();
    contains_path(text, shown.trim_prefix(r"\\?\"))
}

/// `text.contains(path)`, comparing separators loosely on Windows only, where
/// `/` and `\` name the same directory boundary.
fn contains_path(text: &str, path: &str) -> bool {
    if text.contains(path) {
        return true;
    }
    cfg!(windows) && text.replace('\\', "/").contains(&path.replace('\\', "/"))
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-cli-scope-{name}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn run_in(root: &Path, args: &[&str], home: Option<&Path>) -> Output {
    let mut cmd = Command::new(devmap());
    cmd.args(args)
        .current_dir(root)
        .env_remove("DEVMAP_HOME")
        .env_remove("CLAUDE_CONFIG_DIR");
    if let Some(home) = home {
        cmd.env("HOME", home);
    }
    cmd.output()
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

fn write_mcp(path: &Path, command: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        path,
        // Built, not formatted: a Windows path spliced into a JSON literal is
        // `"C:\Users\…"`, an invalid escape, and the host config it writes
        // fails to parse — doctor then correctly reports nothing registered.
        serde_json::json!({"mcpServers": {"devmap": {"type": "stdio", "command": command, "args": ["mcp"]}}})
            .to_string(),
    )
    .unwrap();
}

/// Lay down a Dev Map plugin install the way Claude Code records one: the
/// version directory under the cache, `installed_plugins.json` naming it, and
/// `enabledPlugins` in `settings.json`.
fn install_plugin(home: &Path, version: &str, enabled: bool) -> PathBuf {
    let plugins = home.join(".claude").join("plugins");
    let dir = plugins
        .join("cache")
        .join("devmap-local")
        .join("devmap")
        .join(version);
    write_mcp(&dir.join(".mcp.json"), "devmap");
    std::fs::write(
        plugins.join("installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"devmap@devmap-local": [
            {"scope": "user", "installPath": dir, "version": version}
        ]}})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".claude").join("settings.json"),
        serde_json::json!({"enabledPlugins": {"devmap@devmap-local": enabled}}).to_string(),
    )
    .unwrap();
    dir
}

fn doctor_payload(home: &Path, cwd: &Path) -> Value {
    let out = run_in(cwd, &["--json", "doctor"], Some(home));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    one_json(&out, "doctor")
}

/// The genuine duplicate: one host — Claude Code — loading a user-scope
/// `~/.claude.json` entry and an enabled plugin's `.mcp.json`.
#[test]
fn claude_json_beside_an_enabled_plugin_is_a_duplicate() {
    let home = scratch("doc-home");
    let cwd = scratch("doc-cwd");
    write_mcp(&home.join(".claude.json"), "devmap");
    let plugin = install_plugin(&home, "0.1.1", true);
    let payload = doctor_payload(&home, &cwd);
    let warning = payload
        .get("duplicate_mcp_registration_warning")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        warning.contains("claude-code") && warning.contains(".claude.json"),
        "one host loading two registrations must be reported: {payload}"
    );
    assert!(
        names(warning, &plugin.join(".mcp.json")),
        "must name the plugin's .mcp.json: {warning}"
    );
}

/// Cursor and Claude Code never share a process: one registration in each is
/// two hosts served once apiece, not a duplicate.
#[test]
fn cursor_beside_a_claude_plugin_is_not_a_duplicate() {
    let home = scratch("doc-cross-home");
    let cwd = scratch("doc-cross-cwd");
    write_mcp(&home.join(".cursor").join("mcp.json"), "devmap");
    install_plugin(&home, "0.1.1", true);
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["duplicate_mcp_registration_warning"].is_null(),
        "registrations in different hosts must not warn: {payload}"
    );
    let global = payload["mcp_registrations"]["global"]
        .as_array()
        .expect("global registrations");
    let hosts: Vec<&str> = global.iter().filter_map(|r| r["host"].as_str()).collect();
    assert_eq!(
        hosts.len(),
        2,
        "both registrations are inventoried: {payload}"
    );
    assert!(
        hosts.contains(&"cursor") && hosts.contains(&"claude-code"),
        "{payload}"
    );
}

/// Only an enabled plugin's `.mcp.json` is loaded, so only it counts.
#[test]
fn a_disabled_plugin_is_not_counted_as_a_registration() {
    let home = scratch("doc-disabled-home");
    let cwd = scratch("doc-disabled-cwd");
    write_mcp(&home.join(".claude.json"), "devmap");
    install_plugin(&home, "0.1.1", false);
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["duplicate_mcp_registration_warning"].is_null(),
        "a disabled plugin loads nothing: {payload}"
    );
    let not_loaded = payload["mcp_registrations"]["not_loaded"]
        .as_array()
        .expect("not_loaded registrations");
    assert_eq!(
        not_loaded.len(),
        1,
        "the disabled plugin is still inventoried: {payload}"
    );
}

/// A cache directory from an earlier install is loaded by nothing. It used to
/// count as a second Claude registration and as a version mismatch.
#[test]
fn a_leftover_cache_version_is_neither_a_registration_nor_a_warning() {
    let home = scratch("doc-leftover-home");
    let cwd = scratch("doc-leftover-cwd");
    let leftover = home
        .join(".claude")
        .join("plugins")
        .join("cache")
        .join("devmap-local")
        .join("devmap")
        .join("0.0.1");
    write_mcp(&leftover.join(".mcp.json"), "devmap");
    install_plugin(&home, "0.1.1", true);
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["duplicate_mcp_registration_warning"].is_null(),
        "a leftover cache version is not a registration: {payload}"
    );
    let rows = serde_json::to_string(&payload["mcp_registrations"]).unwrap();
    assert!(
        !rows.contains("0.0.1"),
        "a leftover must not be inventoried as a registration: {rows}"
    );
}

#[test]
fn doctor_warns_when_home_devcouncil_exists_without_a_store() {
    let home = scratch("doc-empty-home");
    std::fs::create_dir_all(home.join(".devcouncil")).unwrap();
    let cwd = scratch("doc-empty-cwd");
    let out = run_in(&cwd, &["--json", "doctor"], Some(&home));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "doctor");
    let warning = payload
        .get("stray_state_warning")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        warning.contains(".devcouncil"),
        "must warn about ~/.devcouncil without a store: {payload}"
    );
}

#[test]
fn doctor_json_embeds_a_build_identifier() {
    let cwd = scratch("doc-build");
    let out = run_in(&cwd, &["--json", "doctor"], None);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "doctor");
    let build = payload.get("build").expect("build object");
    assert!(
        build.get("git").and_then(Value::as_str).is_some()
            || build.get("id").and_then(Value::as_str).is_some(),
        "doctor --json must embed a build identifier: {payload}"
    );
}

#[test]
fn version_line_embeds_a_build_identifier() {
    let cwd = scratch("ver-build");
    let out = run_in(&cwd, &["--version"], None);
    assert!(out.status.success());
    let text = output_stdout(&out);
    assert!(
        text.contains("build "),
        "--version must embed a build identifier: {text:?}"
    );
}

fn output_stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn build_from_home_refuses_instead_of_indexing() {
    let home = scratch("build-home");
    std::fs::create_dir_all(home.join(".devcouncil")).unwrap();
    std::fs::write(home.join("notes.md"), "not a repository\n").unwrap();
    let out = run_in(&home, &["--json", "build"], Some(&home));
    assert!(
        !out.status.success(),
        "devmap build in $HOME must refuse: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        names(&combined, &home),
        "refusal must name the resolved root: {combined}"
    );
    let store = home
        .join(".devcouncil")
        .join("codeintel")
        .join("devmap.sqlite");
    assert!(
        !store.exists(),
        "must not create a store under $HOME: {}",
        store.display()
    );
}

#[test]
fn doctor_warns_when_a_host_config_names_a_missing_binary() {
    let home = scratch("doc-missing-bin");
    let cwd = scratch("doc-missing-cwd");
    let missing = home.join("no-such-devmap-binary");
    write_mcp(&home.join(".claude.json"), &missing.display().to_string());
    let out = run_in(&cwd, &["--json", "doctor"], Some(&home));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "doctor");
    let warning = payload
        .get("missing_binary_warning")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        !warning.is_empty(),
        "a host config pointing at a path that is not a file must not look like a clean doctor: {payload}"
    );
    assert!(
        names(warning, &missing) || warning.contains("no-such-devmap"),
        "warning must name the missing path: {warning}"
    );
    let skew = payload.get("binary_skew_warning");
    assert!(
        skew.is_some(),
        "binary_skew_warning remains a distinct field (null when versions match): {payload}"
    );
}

/// Given a fixture rather than the developer's own machine, for two reasons.
///
/// It used to run against the real `HOME` and assert that *some* listed binary
/// carried a hash — which held only because hashing was unbounded and would
/// therefore pay any price to finish. Now that the binary inventory has a
/// budget, "a hash is always present" is no longer a property of the diagnostic
/// but of how large the binaries on the machine are and how much CPU the
/// machine has to spare; on a loaded host an unoptimised 61 MiB binary does not
/// fit, and reporting that honestly is the fix, not a regression.
///
/// So the binary this test hashes is one it puts there itself, small enough
/// that it fits any budget, and the assertions are strengthened rather than
/// relaxed: *every* listed path must be absolute (it was *some*), and the bare
/// `devmap` named by the host config must resolve onto `PATH` and come back
/// with a real digest.
#[test]
fn doctor_resolves_bare_devmap_and_hashes_binaries() {
    let cwd = scratch("doc-hash");
    let home = scratch("doc-hash-home");
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let discovered = bin.join("devmap");
    std::fs::write(&discovered, b"#!/bin/sh\nexit 0\n").unwrap();
    // A bare command name is the resolution this test is named for: doctor must
    // report where it lands, never echo back "devmap".
    write_mcp(&home.join(".cursor/mcp.json"), "devmap");

    let out = Command::new(devmap())
        .args(["--json", "doctor"])
        .current_dir(&cwd)
        .env("HOME", &home)
        .env_remove("CLAUDE_CONFIG_DIR")
        .env("PATH", &bin)
        .env_remove("DEVMAP_HOME")
        .output()
        .expect("devmap --json doctor");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let payload = one_json(&out, "doctor");
    let binaries = payload["binaries"].as_array().expect("binaries");
    assert!(
        binaries.iter().all(|b| {
            b.get("path")
                .and_then(Value::as_str)
                .is_some_and(|p| Path::new(p).is_absolute())
        }),
        "every listed binary must be a resolved absolute path: {payload}"
    );
    let resolved = discovered.canonicalize().unwrap().display().to_string();
    let row = binaries
        .iter()
        .find(|b| b.get("path").and_then(Value::as_str) == Some(resolved.as_str()))
        .unwrap_or_else(|| panic!("bare `devmap` was not resolved onto PATH: {payload}"));
    assert_eq!(
        row.get("sha256").and_then(Value::as_str).map(str::len),
        Some(64),
        "a discovered binary that fits the budget must be hashed: {row}"
    );
    assert_eq!(row["sha256_status"], "hashed", "{row}");
}

/// Lay down a local-path marketplace the way `/plugin marketplace add <dir>`
/// records one: `known_marketplaces.json` naming `root` as a `directory`
/// source, and `root/.claude-plugin/marketplace.json` listing the plugin at
/// the relative source `./devmap`. Claude Code loads such a plugin in place
/// from `root/devmap`, not from the cache copy `installed_plugins.json`
/// names. Returns the in-place plugin directory, holding a well-formed
/// bundle whose `plugin.json` says `version`.
fn local_marketplace(home: &Path, root: &Path, version: &str) -> PathBuf {
    let plugins = home.join(".claude").join("plugins");
    std::fs::create_dir_all(&plugins).unwrap();
    std::fs::write(
        plugins.join("known_marketplaces.json"),
        serde_json::json!({"devmap-local": {
            "source": {"source": "directory", "path": root},
            "installLocation": root,
        }})
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
    std::fs::write(
        root.join(".claude-plugin").join("marketplace.json"),
        serde_json::json!({"name": "devmap-local", "plugins": [
            {"name": "devmap", "source": "./devmap", "version": version}
        ]})
        .to_string(),
    )
    .unwrap();
    let dir = root.join("devmap");
    write_healthy_plugin(&dir, version);
    dir
}

/// An executable that is absolute on the platform under test: a drive-less
/// `/abs/devmap` is relative on Windows, and doctor rightly flags it there.
const ABS_DEVMAP: &str = if cfg!(windows) {
    "C:/abs/devmap"
} else {
    "/abs/devmap"
};

/// A plugin directory that passes every `plugin_health` check at `version`.
fn write_healthy_plugin(dir: &Path, version: &str) {
    write_mcp(&dir.join(".mcp.json"), "devmap");
    std::fs::create_dir_all(dir.join("hooks")).unwrap();
    std::fs::write(
        dir.join("hooks").join("hooks.json"),
        format!(
            r#"{{"hooks":{{"SessionEnd":[{{"hooks":[{{"type":"command","command":"{ABS_DEVMAP} hook session-end","timeout":3}}]}}]}}}}"#
        ),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
    std::fs::write(
        dir.join(".claude-plugin").join("plugin.json"),
        serde_json::json!({"name": "devmap", "version": version}).to_string(),
    )
    .unwrap();
}

fn global_rows(payload: &Value) -> Vec<String> {
    payload["mcp_registrations"]["global"]
        .as_array()
        .expect("global registrations")
        .iter()
        .filter_map(|row| row["path"].as_str().map(str::to_string))
        .collect()
}

/// A plugin from a local-path marketplace loads in place. The cache copy the
/// install record names is not what a session runs, so a malformed, older
/// cache copy must not raise a warning, and the registration doctor
/// inventories is the in-place `.mcp.json`.
#[test]
fn an_in_place_marketplace_plugin_is_the_copy_doctor_checks() {
    let home = scratch("inplace-home");
    let cwd = scratch("inplace-cwd");
    let market = scratch("inplace-market");
    // The record names a cache copy that is both stale and malformed (no
    // hooks/hooks.json).
    let cache = install_plugin(&home, "0.0.1", true);
    let loaded = local_marketplace(&home, &market, env!("CARGO_PKG_VERSION"));
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "the in-place copy is healthy; the cache copy is not loaded: {payload}"
    );
    let rows = global_rows(&payload);
    assert!(
        rows.iter().any(|row| names(row, &loaded.join(".mcp.json"))),
        "the in-place .mcp.json is the loaded registration: {payload}"
    );
    assert!(
        !rows.iter().any(|row| names(row, &cache.join(".mcp.json"))),
        "the cache copy is not a registration: {payload}"
    );
    let note = payload["plugin_cleanup_note"].as_str().unwrap_or("");
    assert!(
        !(note.contains("safe to delete") && names(note, &cache)),
        "the copy the install record names is not a deletable leftover: {payload}"
    );
}

/// The other direction: the cache copy is current and well-formed, but the
/// in-place copy a session loads has drifted. Checking the cache said nothing.
#[test]
fn a_drifted_in_place_plugin_is_reported_even_when_the_cache_is_current() {
    let home = scratch("drift-home");
    let cwd = scratch("drift-cwd");
    let market = scratch("drift-market");
    let cache = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    write_healthy_plugin(&cache, env!("CARGO_PKG_VERSION"));
    let loaded = local_marketplace(&home, &market, "0.0.1");
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["plugin_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("0.0.1") && names(warning, &loaded),
        "the loaded in-place copy is at 0.0.1 and must be named: {payload}"
    );
}

/// An in-place plugin needs no install record; `enabledPlugins` alone decides
/// whether it loads. Without a record it must still count as a registration.
#[test]
fn an_in_place_plugin_without_an_install_record_still_counts() {
    let home = scratch("norecord-home");
    let cwd = scratch("norecord-cwd");
    let market = scratch("norecord-market");
    let loaded = local_marketplace(&home, &market, env!("CARGO_PKG_VERSION"));
    std::fs::write(
        home.join(".claude").join("settings.json"),
        serde_json::json!({"enabledPlugins": {"devmap@devmap-local": true}}).to_string(),
    )
    .unwrap();
    write_mcp(&home.join(".claude.json"), "devmap");
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains(".claude.json") && names(warning, &loaded.join(".mcp.json")),
        "the user-scope entry duplicates the in-place plugin: {payload}"
    );
}

/// A `file` marketplace source is not resolved to an in-place copy. That is an
/// unanswered question, and it must read as one rather than as a clean check
/// of the cache copy.
#[test]
fn an_unresolved_marketplace_source_is_reported_not_assumed() {
    let home = scratch("filesrc-home");
    let cwd = scratch("filesrc-cwd");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    std::fs::write(
        home.join(".claude/plugins/known_marketplaces.json"),
        serde_json::json!({"devmap-local": {
            "source": {"source": "file", "path": "/m/.claude-plugin/marketplace.json"},
        }})
        .to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["plugin_warning"].as_str().unwrap_or("");
    assert!(
        warning.contains("`file` source") && warning.contains("may not be the one"),
        "{payload}"
    );
}

/// After uninstalling the plugin, `known_marketplaces.json` may still list
/// `devmap-local` while `installed_plugins.json` has no `devmap` record and
/// `enabledPlugins` omits `devmap@devmap-local`. Neither a drifted folder left
/// on disk nor a deleted folder may trigger `plugin_warning`.
#[test]
fn uninstalled_local_marketplace_with_drifted_folder_emits_no_plugin_warning() {
    let home = scratch("uninstalled-drifted-home");
    let cwd = scratch("uninstalled-drifted-cwd");
    let market = scratch("uninstalled-drifted-market");
    local_marketplace(&home, &market, "0.0.1");
    std::fs::write(
        home.join(".claude/plugins/installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        serde_json::json!({"enabledPlugins": {}}).to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "an uninstalled local marketplace plugin must not warn on a leftover drifted folder: {payload}"
    );
}

#[test]
fn uninstalled_local_marketplace_with_deleted_folder_emits_no_plugin_warning() {
    let home = scratch("uninstalled-deleted-home");
    let cwd = scratch("uninstalled-deleted-cwd");
    let market = scratch("uninstalled-deleted-market");
    local_marketplace(&home, &market, env!("CARGO_PKG_VERSION"));
    std::fs::remove_dir_all(&market).unwrap();
    std::fs::write(
        home.join(".claude/plugins/installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        serde_json::json!({"enabledPlugins": {}}).to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "an uninstalled local marketplace plugin must not warn when its folder was deleted: {payload}"
    );
}

/// Explicitly disabling `devmap@devmap-local` suppresses both loaded-copy
/// warnings and marketplace `load_error` warnings.
#[test]
fn disabled_local_marketplace_plugin_suppresses_loaded_and_load_error_warnings() {
    let home = scratch("disabled-loaded-home");
    let cwd = scratch("disabled-loaded-cwd");
    let market = scratch("disabled-loaded-market");
    install_plugin(&home, "0.0.1", false);
    local_marketplace(&home, &market, "0.0.1");
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["plugin_warning"].is_null(),
        "a disabled plugin must not warn on a drifted local marketplace copy: {payload}"
    );

    // Deleting the marketplace folder or switching to an unresolved `file`
    // source must also stay quiet while the plugin is disabled.
    std::fs::remove_dir_all(&market).unwrap();
    let deleted_payload = doctor_payload(&home, &cwd);
    assert!(
        deleted_payload["plugin_warning"].is_null(),
        "a disabled plugin must not warn on a deleted local marketplace folder: {deleted_payload}"
    );

    std::fs::write(
        home.join(".claude/plugins/known_marketplaces.json"),
        serde_json::json!({"devmap-local": {
            "source": {"source": "file", "path": "/m/.claude-plugin/marketplace.json"},
        }})
        .to_string(),
    )
    .unwrap();
    let file_src_payload = doctor_payload(&home, &cwd);
    assert!(
        file_src_payload["plugin_warning"].is_null(),
        "a disabled plugin must not warn on an unresolved `file` marketplace source: {file_src_payload}"
    );
}

fn integrate_claude(home: &Path, project: &Path, extra: &[&str]) -> Value {
    let project_arg = project.display().to_string();
    let mut args = vec![
        "--json",
        "integrate",
        "claude",
        "--project-root",
        &project_arg,
    ];
    args.extend_from_slice(extra);
    let out = run_in(project, &args, Some(home));
    assert!(
        out.status.success(),
        "integrate claude {extra:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    one_json(&out, "integrate claude")
}

fn claude_json_outcome(report: &Value, home: &Path) -> Value {
    report["global_mcp"]
        .as_array()
        .expect("global_mcp outcomes")
        .iter()
        .find(|row| {
            row["path"]
                .as_str()
                .is_some_and(|path| names(path, &home.join(".claude.json")))
        })
        .cloned()
        .unwrap_or_else(|| panic!("no ~/.claude.json outcome: {report}"))
}

/// `~/.claude.json` with an owned unpinned `devmap` entry beside another
/// server and an unrelated top-level key.
fn claude_json_with_devmap(home: &Path) -> PathBuf {
    let path = home.join(".claude.json");
    std::fs::write(
        &path,
        serde_json::json!({
            "numStartups": 7,
            "mcpServers": {
                "devmap": {"type": "stdio", "command": "devmap", "args": ["mcp"]},
                "other": {"type": "stdio", "command": "other", "args": []},
            },
        })
        .to_string(),
    )
    .unwrap();
    path
}

/// The duplicate `devmap doctor` reports came back after every manual removal:
/// `integrate claude` wrote the user-scope entry whether or not the enabled
/// plugin already registered the same server. It now removes our own entry
/// and leaves everything else in the file alone.
#[test]
fn integrate_claude_removes_the_user_scope_duplicate_of_an_enabled_plugin() {
    let home = scratch("int-dup-home");
    let project = scratch("int-dup-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let path = claude_json_with_devmap(&home);
    let report = integrate_claude(&home, &project, &[]);
    let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        after["mcpServers"].get("devmap").is_none(),
        "the duplicate user-scope entry is removed: {after}"
    );
    assert_eq!(after["mcpServers"]["other"]["command"], "other", "{after}");
    assert_eq!(after["numStartups"], 7, "{after}");
    let outcome = claude_json_outcome(&report, &home);
    assert_eq!(outcome["changed"], true, "{report}");
    let note = outcome["note"].as_str().unwrap_or("");
    assert!(
        names(note, &plugin.join(".mcp.json")),
        "the note names the plugin registration that made it a duplicate: {report}"
    );
    // A second run has nothing left to do.
    let again = integrate_claude(&home, &project, &[]);
    assert_eq!(
        claude_json_outcome(&again, &home)["changed"],
        false,
        "{again}"
    );
}

/// The DevMap skills, as the plugin bundle ships them, under `plugin/skills`.
fn ship_plugin_skills(plugin: &Path) -> Vec<String> {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("skills");
    let mut shipped = Vec::new();
    for entry in std::fs::read_dir(&source).expect("the shipped skills directory") {
        let name = entry.unwrap().file_name().to_string_lossy().to_string();
        let dir = plugin.join("skills").join(&name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(source.join(&name).join("SKILL.md"), dir.join("SKILL.md")).unwrap();
        shipped.push(name);
    }
    assert_eq!(shipped.len(), 5, "the five DevMap skills: {shipped:?}");
    shipped
}

/// Claude Code listed every DevMap skill twice, `devmap-impact` and
/// `devmap:devmap-impact`, because `integrate claude` installed project copies
/// of the skills the enabled plugin already ships: 229 prompt tokens in every
/// session (benchmarks/agenttokens, PREREG.md "MCP and skills trim").
#[test]
fn integrate_claude_withholds_project_skills_the_enabled_plugin_ships() {
    let home = scratch("int-skills-home");
    let project = scratch("int-skills-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let skill_names = ship_plugin_skills(&plugin);
    let report = integrate_claude(&home, &project, &[]);
    for name in &skill_names {
        assert!(
            !project
                .join(".claude/skills")
                .join(name)
                .join("SKILL.md")
                .exists(),
            "{name} was installed beside the plugin's copy: {report}"
        );
    }
    assert_eq!(report["skills_written"], serde_json::json!([]), "{report}");
    let withheld = report["skills_withheld"].as_str().unwrap_or_else(|| {
        panic!("a withheld install must say so, not read as a current one: {report}")
    });
    assert!(names(withheld, &plugin.join("skills")), "{report}");

    // `--check` agrees: nothing is DevMap's to write, so nothing differs.
    let checked = integrate_claude(&home, &project, &["--check"]);
    assert_eq!(
        checked["skills_differing"],
        serde_json::json!([]),
        "{checked}"
    );
    assert!(checked["skills_withheld"].is_string(), "{checked}");
}

/// Copies an earlier install wrote are reported, not removed: integrate never
/// removes skills.
#[test]
fn integrate_claude_names_earlier_project_skills_beside_the_plugin() {
    let home = scratch("int-skills-old-home");
    let project = scratch("int-skills-old-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let skill_names = ship_plugin_skills(&plugin);
    let earlier = project
        .join(".claude/skills")
        .join(&skill_names[0])
        .join("SKILL.md");
    std::fs::create_dir_all(earlier.parent().unwrap()).unwrap();
    std::fs::write(&earlier, "earlier").unwrap();
    let report = integrate_claude(&home, &project, &[]);
    assert_eq!(std::fs::read_to_string(&earlier).unwrap(), "earlier");
    // Each note as text, since serialized, a Windows path's separators are
    // escaped; and through `names`, since the report names the canonical
    // `\\?\` path where the test holds the short 8.3 one.
    let named = report["notes"].as_array().is_some_and(|notes| {
        notes
            .iter()
            .filter_map(|note| note.as_str())
            .any(|note| note.contains("delete them by hand") && names(note, &earlier))
    });
    assert!(named, "{report}");
}

/// Without the skills in the plugin, or without an enabled plugin, the project
/// copy is the only one, and it is installed as before.
#[test]
fn integrate_claude_installs_project_skills_when_no_enabled_plugin_ships_them() {
    for (label, enabled, ship) in [("noskills", true, false), ("disabled", false, true)] {
        let home = scratch(&format!("int-skills-{label}-home"));
        let project = scratch(&format!("int-skills-{label}-project"));
        let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), enabled);
        if ship {
            ship_plugin_skills(&plugin);
        }
        let report = integrate_claude(&home, &project, &[]);
        assert!(
            project.join(".claude/skills/devmap/SKILL.md").is_file(),
            "{label}: {report}"
        );
        assert!(report["skills_withheld"].is_null(), "{label}: {report}");
    }
}

#[test]
fn integrate_claude_dry_run_reports_the_removal_without_writing() {
    let home = scratch("int-dry-home");
    let project = scratch("int-dry-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let path = claude_json_with_devmap(&home);
    let before = std::fs::read(&path).unwrap();
    let report = integrate_claude(&home, &project, &["--dry-run"]);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before,
        "dry-run writes nothing"
    );
    let outcome = claude_json_outcome(&report, &home);
    assert_eq!(outcome["changed"], true, "{report}");
    // A pending removal, not a pending rewrite of the entry.
    assert!(
        names(
            outcome["note"].as_str().unwrap_or(""),
            &plugin.join(".mcp.json")
        ),
        "{report}"
    );
}

/// No user-scope entry and an enabled plugin: nothing is written, and the
/// report says why rather than staying silent.
#[test]
fn integrate_claude_does_not_write_beside_an_enabled_plugin() {
    let home = scratch("int-skip-home");
    let project = scratch("int-skip-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let report = integrate_claude(&home, &project, &[]);
    let path = home.join(".claude.json");
    if path.exists() {
        let after: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(after["mcpServers"].get("devmap").is_none(), "{after}");
    }
    let outcome = claude_json_outcome(&report, &home);
    assert_eq!(outcome["changed"], false, "{report}");
    assert!(
        names(
            outcome["note"].as_str().unwrap_or(""),
            &plugin.join(".mcp.json")
        ),
        "{report}"
    );
}

/// A disabled plugin loads nothing, so the user-scope entry is the only
/// registration and is still written.
#[test]
fn integrate_claude_registers_when_the_plugin_is_disabled() {
    let home = scratch("int-off-home");
    let project = scratch("int-off-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), false);
    let report = integrate_claude(&home, &project, &[]);
    let after: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert!(after["mcpServers"].get("devmap").is_some(), "{after}");
    assert_eq!(
        claude_json_outcome(&report, &home)["changed"],
        true,
        "{report}"
    );
}

/// A pinned user-scope entry is a deliberate choice, not the unpinned
/// duplicate; it is reported and left in place.
#[test]
fn integrate_claude_leaves_a_pinned_user_scope_entry() {
    let home = scratch("int-pin-home");
    let project = scratch("int-pin-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let path = home.join(".claude.json");
    let pinned = serde_json::json!({"mcpServers": {"devmap": {
        "type": "stdio", "command": "devmap", "args": ["--root", "/some/repo", "mcp"]
    }}})
    .to_string();
    std::fs::write(&path, &pinned).unwrap();
    let report = integrate_claude(&home, &project, &[]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), pinned);
    let outcome = claude_json_outcome(&report, &home);
    assert_eq!(outcome["changed"], false, "{report}");
    assert!(
        outcome["note"].as_str().unwrap_or("").contains("pinned"),
        "{report}"
    );
}

fn project_mcp_outcome(report: &Value, path: &Path) -> Value {
    report["project_mcp"]
        .as_array()
        .expect("project_mcp outcomes")
        .iter()
        .find(|row| row["path"].as_str().is_some_and(|p| names(p, path)))
        .cloned()
        .unwrap_or_else(|| panic!("no {} outcome: {report}", path.display()))
}

fn devmap_entry(path: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(path).ok()?;
    let document: Value = serde_json::from_str(&text).unwrap();
    document["mcpServers"].get("devmap").cloned()
}

/// Claude Code loads the project `.mcp.json` too, and the `--root` entry
/// integrate offered there names an absolute path the plugin's bare `devmap`
/// never matches — so beside the enabled plugin it was a second server.
#[test]
fn integrate_claude_withholds_the_project_entry_beside_an_enabled_plugin() {
    let home = scratch("int-proj-skip-home");
    let project = scratch("int-proj-skip-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let report = integrate_claude(&home, &project, &[]);
    let mcp = project.join(".mcp.json");
    assert!(
        devmap_entry(&mcp).is_none(),
        "no project entry beside the enabled plugin: {report}"
    );
    let outcome = project_mcp_outcome(&report, &mcp);
    assert_eq!(outcome["changed"], false, "{report}");
    assert!(
        names(
            outcome["note"].as_str().unwrap_or(""),
            &plugin.join(".mcp.json")
        ),
        "the note names the plugin registration: {report}"
    );
    assert!(
        !project.join(".claude").join("mcp.json").exists(),
        "no host reads .claude/mcp.json: {report}"
    );
}

/// An unpinned entry this installer wrote — the Go adapter's old shape — is
/// removed rather than rewritten to `--root`, and the rest of the file stays.
#[test]
fn integrate_claude_removes_an_owned_project_entry_beside_an_enabled_plugin() {
    let home = scratch("int-proj-rm-home");
    let project = scratch("int-proj-rm-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let mcp = project.join(".mcp.json");
    std::fs::write(
        &mcp,
        serde_json::json!({"mcpServers": {
            "devmap": {"command": "/opt/bin/devmap", "args": ["mcp"]},
            "devcouncil": {"command": "devcouncil", "args": ["mcp"]},
        }})
        .to_string(),
    )
    .unwrap();
    let report = integrate_claude(&home, &project, &[]);
    assert!(devmap_entry(&mcp).is_none(), "{report}");
    let after: Value = serde_json::from_str(&std::fs::read_to_string(&mcp).unwrap()).unwrap();
    assert_eq!(
        after["mcpServers"]["devcouncil"]["command"], "devcouncil",
        "{after}"
    );
    assert_eq!(
        project_mcp_outcome(&report, &mcp)["changed"],
        true,
        "{report}"
    );
    let again = integrate_claude(&home, &project, &[]);
    assert_eq!(
        project_mcp_outcome(&again, &mcp)["changed"],
        false,
        "{again}"
    );
}

/// A pinned project entry beside the plugin is left, but the note says Claude
/// Code can load it as a second server rather than calling it harmless.
#[test]
fn integrate_claude_leaves_a_pinned_project_entry_and_says_it_duplicates() {
    let home = scratch("int-proj-pin-home");
    let project = scratch("int-proj-pin-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let mcp = project.join(".mcp.json");
    let pinned = serde_json::json!({"mcpServers": {"devmap": {
        "type": "stdio", "command": "devmap", "args": ["--root", "/some/repo", "mcp"]
    }}})
    .to_string();
    std::fs::write(&mcp, &pinned).unwrap();
    let report = integrate_claude(&home, &project, &[]);
    assert_eq!(std::fs::read_to_string(&mcp).unwrap(), pinned);
    let outcome = project_mcp_outcome(&report, &mcp);
    assert_eq!(outcome["changed"], false, "{report}");
    let note = outcome["note"].as_str().unwrap_or("");
    assert!(
        note.contains("pinned") && note.contains("second server"),
        "{report}"
    );
}

/// Without the plugin the project entry is still offered, but only in the
/// `.mcp.json` Claude Code documents; `.claude/mcp.json` is named nowhere.
#[test]
fn integrate_claude_without_the_plugin_offers_only_the_documented_project_file() {
    let home = scratch("int-proj-off-home");
    let project = scratch("int-proj-off-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), false);
    let report = integrate_claude(&home, &project, &[]);
    let entry = devmap_entry(&project.join(".mcp.json"))
        .unwrap_or_else(|| panic!("the project entry is offered: {report}"));
    assert_eq!(entry["args"][0], "--root", "{entry}");
    assert!(
        !project.join(".claude").join("mcp.json").exists(),
        "{report}"
    );
}

/// The project `.mcp.json` is a Claude Code registration, so a pinned entry
/// there beside the enabled plugin is a duplicate doctor can see.
#[test]
fn a_project_mcp_json_beside_an_enabled_plugin_is_a_duplicate() {
    let home = scratch("doc-proj-home");
    let cwd = scratch("doc-proj-cwd");
    install_plugin(&home, "0.1.1", true);
    std::fs::write(
        cwd.join(".mcp.json"),
        serde_json::json!({"mcpServers": {"devmap": {
            "type": "stdio", "command": "/opt/bin/devmap", "args": ["--root", cwd, "mcp"]
        }}})
        .to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains("claude-code") && names(warning, &cwd.join(".mcp.json")),
        "a project entry beside the plugin must be reported: {payload}"
    );
}

/// `disabledMcpjsonServers` blocks a project server in every mode, so a
/// rejected entry is inventoried as not loaded and is no duplicate.
#[test]
fn a_rejected_project_server_is_not_a_duplicate() {
    let home = scratch("doc-proj-rej-home");
    let cwd = scratch("doc-proj-rej-cwd");
    install_plugin(&home, "0.1.1", true);
    write_mcp(&cwd.join(".mcp.json"), "/opt/bin/devmap");
    std::fs::create_dir_all(cwd.join(".claude")).unwrap();
    std::fs::write(
        cwd.join(".claude").join("settings.local.json"),
        serde_json::json!({"disabledMcpjsonServers": ["devmap"]}).to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["duplicate_mcp_registration_warning"].is_null(),
        "a rejected project server loads nothing: {payload}"
    );
    let not_loaded = serde_json::to_string(&payload["mcp_registrations"]["not_loaded"]).unwrap();
    assert!(not_loaded.contains("disabledMcpjsonServers"), "{payload}");
}

/// Claude Code matches its own scopes by name and connects once, so a
/// user-scope and a project `devmap` with no plugin are one server, not two.
/// Beside the enabled plugin the pair is still one server — plus the plugin.
#[test]
fn user_and_project_scope_entries_are_one_claude_server() {
    let home = scratch("doc-scopes-home");
    let cwd = scratch("doc-scopes-cwd");
    write_mcp(&home.join(".claude.json"), "/opt/bin/devmap");
    write_mcp(&cwd.join(".mcp.json"), "/opt/bin/devmap");
    install_plugin(&home, "0.1.1", false);
    let payload = doctor_payload(&home, &cwd);
    assert!(
        payload["duplicate_mcp_registration_warning"].is_null(),
        "same-named entries in Claude Code's own scopes collapse: {payload}"
    );
    install_plugin(&home, "0.1.1", true);
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains(".claude.json") && names(warning, &cwd.join(".mcp.json")),
        "beside the plugin both scope entries are named: {payload}"
    );
}

/// A registered linked worktree with a `devmap` file under `rust/target/debug`,
/// so the receipt's lane note can be tested wherever the suite itself runs.
fn lane_binary() -> PathBuf {
    let root = scratch("lane-note");
    let git = |dir: &Path, args: &[&str]| {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let main = root.join("main");
    std::fs::create_dir_all(&main).unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["commit", "-q", "--allow-empty", "-m", "init"]);
    let lane = root.join("lane");
    git(
        &main,
        &[
            "worktree",
            "add",
            "-q",
            lane.to_str().unwrap(),
            "-b",
            "lane",
        ],
    );
    let bin = lane.join("rust/target/debug/devmap");
    std::fs::create_dir_all(bin.parent().unwrap()).unwrap();
    std::fs::write(&bin, b"x").unwrap();
    bin
}

fn has_lane_note(report: &Value) -> bool {
    report["notes"].as_array().is_some_and(|notes| {
        notes
            .iter()
            .any(|n| n.as_str().is_some_and(|n| n.contains("linked worktree")))
    })
}

/// The lane note follows the documents after the run: a write and an
/// already-current entry both name the lane binary and get the note; a
/// `retire_beside_plugin` removal leaves nothing to break and gets none.
#[test]
fn integrate_claude_notes_a_lane_binary_only_while_an_entry_names_it() {
    let bin = lane_binary();
    let bin_arg = bin.display().to_string();
    let home = scratch("lane-note-home");
    let project = scratch("lane-note-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), false);
    let wrote = integrate_claude(&home, &project, &["--binary", &bin_arg]);
    assert_eq!(
        claude_json_outcome(&wrote, &home)["changed"],
        true,
        "{wrote}"
    );
    assert!(
        has_lane_note(&wrote),
        "a write names the lane binary: {wrote}"
    );
    let current = integrate_claude(&home, &project, &["--binary", &bin_arg]);
    assert_eq!(
        claude_json_outcome(&current, &home)["changed"],
        false,
        "{current}"
    );
    assert!(
        has_lane_note(&current),
        "an already-current entry still breaks: {current}"
    );

    let home = scratch("lane-note-retire-home");
    let project = scratch("lane-note-retire-project");
    install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    std::fs::write(
        home.join(".claude.json"),
        serde_json::json!({"mcpServers": {"devmap": {"command": bin_arg, "args": ["mcp"]}}})
            .to_string(),
    )
    .unwrap();
    let retired = integrate_claude(&home, &project, &["--binary", &bin_arg]);
    assert_eq!(
        claude_json_outcome(&retired, &home)["changed"],
        true,
        "{retired}"
    );
    assert!(
        !has_lane_note(&retired),
        "a removal breaks nothing: {retired}"
    );
    assert!(
        devmap_entry(&home.join(".claude.json")).is_none(),
        "{retired}"
    );
}

/// Warp's document *is* the server map (no container key), so a reader that
/// hard-codes `mcpServers` misses it.
#[test]
fn integrate_warp_notes_a_lane_binary_in_a_rootless_document() {
    let bin = lane_binary();
    let bin_arg = bin.display().to_string();
    let home = scratch("lane-warp-home");
    let project = scratch("lane-warp-project");
    let project_arg = project.display().to_string();
    let out = run_in(
        &project,
        &[
            "--json",
            "integrate",
            "warp",
            "--project-root",
            &project_arg,
            "--binary",
            &bin_arg,
        ],
        Some(&home),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = one_json(&out, "integrate warp");
    assert!(has_lane_note(&report), "{report}");
}

/// A sibling Claude profile (`~/.claude-chandra`) holding both its own
/// `.claude.json` and an enabled `devmap` plugin must be caught even when
/// `CLAUDE_CONFIG_DIR` is unset and the default `~/.claude` profile is clean.
#[test]
fn sibling_claude_profile_duplicate_is_detected() {
    let home = scratch("sibling-claude-home");
    let cwd = scratch("sibling-claude-cwd");
    let profile = home.join(".claude-chandra");
    write_mcp(&profile.join(".claude.json"), "/abs/devmap");
    let plugin_dir = profile.join("plugins/cache/devmap-local/devmap/0.2.5");
    write_mcp(&plugin_dir.join(".mcp.json"), "/abs/devmap");
    std::fs::write(
        profile.join("plugins/installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"devmap@devmap-local": [
            {"scope": "user", "installPath": plugin_dir, "version": "0.2.5"}
        ]}})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        profile.join("settings.json"),
        serde_json::json!({"enabledPlugins": {"devmap@devmap-local": true}}).to_string(),
    )
    .unwrap();

    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains("claude-code (.claude-chandra)")
            && names(warning, &profile.join(".claude.json"))
            && names(warning, &plugin_dir.join(".mcp.json")),
        "sibling profile duplicate must be reported: {payload}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Antigravity global `~/.gemini/config/mcp_config.json` beside an installed
/// plugin under `~/.gemini/config/plugins/` that also spawns `gitpulse-mcp` /
/// `waylode-mcp` (without `WAYLODE_MCP_NO_DEVMAP=1`) is detected as a duplicate.
#[test]
fn antigravity_global_and_plugin_embedded_duplicate_is_detected() {
    let home = scratch("agy-dup-home");
    let cwd = scratch("agy-dup-cwd");
    let global = home.join(".gemini/config/mcp_config.json");
    std::fs::create_dir_all(global.parent().unwrap()).unwrap();
    std::fs::write(
        &global,
        serde_json::json!({"mcpServers": {
            "gitpulse": {"command": "/Users/example/.cargo/bin/gitpulse-mcp"}
        }})
        .to_string(),
    )
    .unwrap();
    let plugin_mcp = home.join(".gemini/config/plugins/gitpulse/mcp.json");
    std::fs::create_dir_all(plugin_mcp.parent().unwrap()).unwrap();
    std::fs::write(
        &plugin_mcp,
        serde_json::json!({"mcpServers": {
            "gitpulse": {"type": "stdio", "command": "./bin/gitpulse-mcp"}
        }})
        .to_string(),
    )
    .unwrap();

    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains("antigravity")
            && warning.contains("WAYLODE_MCP_NO_DEVMAP=1")
            && names(warning, &global)
            && names(warning, &plugin_mcp),
        "antigravity global + plugin embedded duplicate must be caught: {payload}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

/// Standalone `devmap` beside embedded `waylode-mcp` (without
/// `WAYLODE_MCP_NO_DEVMAP=1`) is detected across Codex TOML, OpenCode JSON,
/// and Claude Code; setting `WAYLODE_MCP_NO_DEVMAP=1` suppresses the duplicate.
#[test]
fn embedded_waylode_beside_standalone_devmap_is_detected_and_no_devmap_env_clears_it() {
    // Codex TOML
    let home = scratch("codex-embed-home");
    let cwd = scratch("codex-embed-cwd");
    let codex = home.join(".codex/config.toml");
    std::fs::create_dir_all(codex.parent().unwrap()).unwrap();
    std::fs::write(
        &codex,
        "[mcp_servers.devmap]\ncommand = \"/abs/devmap\"\nargs = [\"mcp\"]\n\n\
         [mcp_servers.waylode]\ncommand = \"/abs/waylode-mcp\"\nargs = []\n",
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains("codex") && warning.contains("WAYLODE_MCP_NO_DEVMAP=1"),
        "codex standalone + embedded waylode-mcp must warn: {payload}"
    );
    std::fs::write(
        &codex,
        "[mcp_servers.devmap]\ncommand = \"/abs/devmap\"\nargs = [\"mcp\"]\n\n\
         [mcp_servers.waylode]\ncommand = \"/abs/waylode-mcp\"\nargs = []\n\
         [mcp_servers.waylode.env]\nWAYLODE_MCP_NO_DEVMAP = \"1\"\n",
    )
    .unwrap();
    let clean = doctor_payload(&home, &cwd);
    assert!(
        clean["duplicate_mcp_registration_warning"].is_null(),
        "WAYLODE_MCP_NO_DEVMAP=1 must clear the codex duplicate warning: {clean}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);

    // OpenCode JSON
    let home = scratch("opencode-embed-home");
    let cwd = scratch("opencode-embed-cwd");
    let oc = home.join(".config/opencode/opencode.json");
    std::fs::create_dir_all(oc.parent().unwrap()).unwrap();
    std::fs::write(
        &oc,
        serde_json::json!({
            "mcp": {
                "devmap": {"type": "local", "command": ["/abs/devmap", "mcp"], "enabled": true},
                "waylode": {"type": "local", "command": ["/abs/waylode-mcp"], "enabled": true}
            }
        })
        .to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains("opencode") && warning.contains("WAYLODE_MCP_NO_DEVMAP=1"),
        "opencode standalone + embedded waylode-mcp must warn: {payload}"
    );
    std::fs::write(
        &oc,
        serde_json::json!({
            "mcp": {
                "devmap": {"type": "local", "command": ["/abs/devmap", "mcp"], "enabled": true},
                "waylode": {
                    "type": "local",
                    "command": ["/abs/waylode-mcp"],
                    "enabled": true,
                    "environment": {"WAYLODE_MCP_NO_DEVMAP": "1"}
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let clean = doctor_payload(&home, &cwd);
    assert!(
        clean["duplicate_mcp_registration_warning"].is_null(),
        "WAYLODE_MCP_NO_DEVMAP=1 must clear the opencode duplicate warning: {clean}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);

    // Claude Code: enabled waylode plugin beside standalone devmap in ~/.claude.json
    let home = scratch("claude-waylode-plugin-home");
    let cwd = scratch("claude-waylode-plugin-cwd");
    write_mcp(&home.join(".claude.json"), "/abs/devmap");
    let waylode_plugin = home.join(".claude/plugins/cache/waylode-local/waylode/0.2.0");
    std::fs::create_dir_all(&waylode_plugin).unwrap();
    std::fs::write(
        waylode_plugin.join(".mcp.json"),
        serde_json::json!({"mcpServers": {"waylode": {"command": "/abs/waylode-mcp"}}}).to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".claude/plugins/installed_plugins.json"),
        serde_json::json!({"version": 2, "plugins": {"waylode@waylode-local": [
            {"scope": "user", "installPath": waylode_plugin, "version": "0.2.0"}
        ]}})
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        home.join(".claude/settings.json"),
        serde_json::json!({"enabledPlugins": {"waylode@waylode-local": true}}).to_string(),
    )
    .unwrap();
    let payload = doctor_payload(&home, &cwd);
    let warning = payload["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        warning.contains("claude-code")
            && warning.contains("waylode@waylode-local")
            && warning.contains("WAYLODE_MCP_NO_DEVMAP=1"),
        "enabled waylode plugin beside standalone devmap must warn: {payload}"
    );
    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&cwd);
}

fn integrate_claude_raw(home: &Path, project: &Path, extra: &[&str]) -> (bool, Value) {
    let project_arg = project.display().to_string();
    let mut args = vec![
        "--json",
        "integrate",
        "claude",
        "--project-root",
        &project_arg,
    ];
    args.extend_from_slice(extra);
    let out = run_in(project, &args, Some(home));
    let stdout = String::from_utf8_lossy(&out.stdout);
    // Under failing `--check`, CLI prints the report JSON first and the error
    // envelope second; decode the first JSON object.
    let mut stream = serde_json::Deserializer::from_str(&stdout).into_iter::<Value>();
    let first = stream
        .next()
        .unwrap_or_else(|| {
            panic!(
                "no JSON in stdout={stdout:?} stderr={}",
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .unwrap_or_else(|err| panic!("bad JSON ({err}) in stdout={stdout:?}"));
    (out.status.success(), first)
}

#[test]
fn integrate_claude_strict_drift_and_retire_duplicates_end_to_end() {
    let home = scratch("retire-e2e-home");
    let project = scratch("retire-e2e-project");

    // 1. Pre-plugin install: writes `--root <project>` into `.mcp.json` and 5 skills into `.claude/skills/`.
    let pre = integrate_claude(&home, &project, &[]);
    assert!(devmap_entry(&project.join(".mcp.json")).is_some(), "{pre}");
    assert!(project.join(".claude/skills/devmap/SKILL.md").is_file());
    assert!(project.join(".devcouncil-skills.json").is_file());

    // 2. Enable the DevMap Claude plugin with its 5 skills.
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let skill_names = ship_plugin_skills(&plugin);

    // 3. `--check` fails non-zero and marks `.mcp.json` and `.claude/skills/` as needing attention.
    let (ok, checked) = integrate_claude_raw(&home, &project, &["--check"]);
    assert!(
        !ok,
        "integrate --check must fail on stranded duplicates: {checked}"
    );
    assert_eq!(checked["check_ok"], false, "{checked}");
    let mcp_outcome = project_mcp_outcome(&checked, &project.join(".mcp.json"));
    assert_eq!(mcp_outcome["needs_attention"], true, "{checked}");
    assert_eq!(mcp_outcome["changed"], false, "{checked}");
    assert!(
        mcp_outcome["note"]
            .as_str()
            .unwrap_or("")
            .contains("--retire-duplicates"),
        "{checked}"
    );
    assert_eq!(
        checked["skills_duplicate"].as_array().map(Vec::len),
        Some(skill_names.len()),
        "{checked}"
    );

    // 4. Default `devmap integrate claude` (no `--retire-duplicates`) is non-destructive
    //    but still reports needs_attention / check_ok: false.
    let before_mcp = std::fs::read_to_string(project.join(".mcp.json")).unwrap();
    let default_run = integrate_claude(&home, &project, &[]);
    assert_eq!(
        std::fs::read_to_string(project.join(".mcp.json")).unwrap(),
        before_mcp
    );
    for name in &skill_names {
        assert!(project
            .join(".claude/skills")
            .join(name)
            .join("SKILL.md")
            .is_file());
    }
    assert_eq!(default_run["check_ok"], false, "{default_run}");
    assert_eq!(
        project_mcp_outcome(&default_run, &project.join(".mcp.json"))["needs_attention"],
        true,
        "{default_run}"
    );

    // 5. `devmap doctor` reports both duplicate MCP and duplicate skills warnings (read-only).
    let doc_before = doctor_payload(&home, &project);
    let mcp_warn = doc_before["duplicate_mcp_registration_warning"]
        .as_str()
        .unwrap_or("");
    let skills_warn = doc_before["duplicate_skills_warning"]
        .as_str()
        .unwrap_or("");
    assert!(
        mcp_warn.contains("--retire-duplicates"),
        "doctor duplicate_mcp_registration_warning must suggest --retire-duplicates: {doc_before}"
    );
    assert!(
        skills_warn.contains("--retire-duplicates") && skills_warn.contains(".claude"),
        "doctor duplicate_skills_warning must name paths and --retire-duplicates: {doc_before}"
    );

    // 6. Opt-in `--retire-duplicates` removes self-owned `--root` and receipt-verified skills.
    let retired = integrate_claude(&home, &project, &["--retire-duplicates"]);
    assert!(
        devmap_entry(&project.join(".mcp.json")).is_none(),
        "self-owned --root entry must be removed: {retired}"
    );
    for name in &skill_names {
        assert!(
            !project
                .join(".claude/skills")
                .join(name)
                .join("SKILL.md")
                .exists(),
            "{name} must be retired: {retired}"
        );
    }
    assert_eq!(
        retired["skills_retired"].as_array().map(Vec::len),
        Some(skill_names.len()),
        "{retired}"
    );
    assert_eq!(
        retired["skills_duplicate"],
        serde_json::json!([]),
        "{retired}"
    );

    // 7. After retirement, `--check` exits 0 and `doctor` reports clean on both warnings.
    let (ok_after, checked_after) = integrate_claude_raw(&home, &project, &["--check"]);
    assert!(
        ok_after,
        "integrate --check must exit 0 after retirement: {checked_after}"
    );
    assert_eq!(checked_after["check_ok"], true, "{checked_after}");
    let doc_after = doctor_payload(&home, &project);
    assert!(
        doc_after["duplicate_mcp_registration_warning"].is_null(),
        "doctor MCP warning must be null after retirement: {doc_after}"
    );
    assert!(
        doc_after["duplicate_skills_warning"].is_null(),
        "doctor skills warning must be null after retirement: {doc_after}"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project);
}

#[test]
fn integrate_claude_retire_duplicates_preserves_custom_pins_and_modified_skills() {
    let home = scratch("retire-keep-home");
    let project = scratch("retire-keep-project");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let skill_names = ship_plugin_skills(&plugin);

    // Custom `--db` pin in `.mcp.json` and a locally modified skill in `.claude/skills/`.
    let mcp = project.join(".mcp.json");
    let custom_db = serde_json::json!({"mcpServers": {"devmap": {
        "type": "stdio", "command": "/opt/bin/devmap", "args": ["--db", "/custom/store.sqlite", "mcp"]
    }}})
    .to_string();
    std::fs::write(&mcp, &custom_db).unwrap();
    let modified_skill = project
        .join(".claude/skills")
        .join(&skill_names[0])
        .join("SKILL.md");
    std::fs::create_dir_all(modified_skill.parent().unwrap()).unwrap();
    std::fs::write(&modified_skill, "user customized skill\n").unwrap();

    let retired = integrate_claude(&home, &project, &["--retire-duplicates"]);
    assert_eq!(std::fs::read_to_string(&mcp).unwrap(), custom_db);
    assert_eq!(
        std::fs::read_to_string(&modified_skill).unwrap(),
        "user customized skill\n"
    );
    assert_eq!(
        project_mcp_outcome(&retired, &mcp)["needs_attention"],
        true,
        "{retired}"
    );
    assert_eq!(
        retired["skills_duplicate"].as_array().map(Vec::len),
        Some(1),
        "{retired}"
    );
    let (ok, checked) = integrate_claude_raw(&home, &project, &["--check"]);
    assert!(
        !ok,
        "--check must still fail on custom --db pin and modified skill: {checked}"
    );

    // Foreign `--root` pin must also be preserved.
    let foreign_root = serde_json::json!({"mcpServers": {"devmap": {
        "type": "stdio", "command": "/opt/bin/devmap", "args": ["--root", "/other/repo", "mcp"]
    }}})
    .to_string();
    std::fs::write(&mcp, &foreign_root).unwrap();
    let retired_foreign = integrate_claude(&home, &project, &["--retire-duplicates"]);
    assert_eq!(std::fs::read_to_string(&mcp).unwrap(), foreign_root);
    assert_eq!(
        project_mcp_outcome(&retired_foreign, &mcp)["needs_attention"],
        true,
        "{retired_foreign}"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project);
}

#[cfg(unix)]
#[test]
fn integrate_claude_rejects_symlink_mcp_json_beside_plugin() {
    use std::os::unix::fs::symlink;
    let home = scratch("retire-sym-home");
    let project = scratch("retire-sym-project");
    let outside = scratch("retire-sym-outside");
    let plugin = install_plugin(&home, env!("CARGO_PKG_VERSION"), true);
    let _ = ship_plugin_skills(&plugin);

    let target = outside.join("real.mcp.json");
    let content = serde_json::json!({"mcpServers": {"devmap": {
        "type": "stdio", "command": "/opt/bin/devmap", "args": ["--root", &project, "mcp"]
    }}})
    .to_string();
    std::fs::write(&target, &content).unwrap();
    symlink(&target, project.join(".mcp.json")).unwrap();

    let project_arg = project.display().to_string();
    let out = run_in(
        &project,
        &[
            "--json",
            "integrate",
            "claude",
            "--project-root",
            &project_arg,
            "--retire-duplicates",
        ],
        Some(&home),
    );
    assert!(!out.status.success(), "symlink .mcp.json must be refused");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), content);

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&project);
    let _ = std::fs::remove_dir_all(&outside);
}
