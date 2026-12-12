//! Integration tests for unified host registry diagnostics, `--root` isolation,
//! Warp bare-map MCP configs, Codex plugin hooks, and OpenCode plugin modules.

use crate::common::host_cmd::{place_binary, put, run, scratch};
use serde_json::Value;

fn doctor_json(args: &[&str], cwd: &std::path::Path, home: &std::path::Path) -> Value {
    let out = run(args, cwd, home, Some("/usr/bin:/bin"));
    assert_eq!(
        out.status,
        Some(0),
        "devmap {:?} failed:\nstdout: {}\nstderr: {}",
        args,
        out.stdout,
        out.stderr
    );
    serde_json::from_str(&out.stdout)
        .unwrap_or_else(|e| panic!("output is not JSON ({e}): {}\n{}", out.stdout, out.stderr))
}

#[test]
fn doctor_and_paths_with_root_inspect_target_repo_only_from_other_cwd() {
    let home = scratch("root-iso-home");
    let repo_a = scratch("root-iso-a");
    let repo_b = scratch("root-iso-b");
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();

    let missing_a = "/nonexistent/repo-a/devmap";
    let missing_b = "/nonexistent/repo-b/devmap";

    // repoA: missing binary in Cursor config + duplicate embedded provider in Warp config.
    put(
        &repo_a.join(".cursor/mcp.json"),
        &serde_json::json!({
            "mcpServers": {
                "devmap": { "command": missing_a, "args": ["mcp"] }
            }
        })
        .to_string(),
    );
    put(
        &repo_a.join(".devcouncil/integrations/warp-mcp.json"),
        &serde_json::json!({
            "devmap": { "command": "./devmap", "args": ["mcp"] },
            "waylode": { "command": "waylode-mcp" }
        })
        .to_string(),
    );

    // repoB: completely different missing binary and MCP config that must NOT leak.
    put(
        &repo_b.join(".cursor/mcp.json"),
        &serde_json::json!({
            "mcpServers": {
                "devmap": { "command": missing_b, "args": ["mcp"] }
            }
        })
        .to_string(),
    );

    let root_a = repo_a.to_str().unwrap();

    // Run `devmap --root <repoA> doctor --json` from cwd = <repoB>.
    let doc = doctor_json(&["--root", root_a, "doctor", "--json"], &repo_b, &home);
    let doc_text = doc.to_string();
    assert!(
        doc_text.contains(missing_a),
        "expected repoA binary in doctor output: {doc}"
    );
    assert!(
        !doc_text.contains(missing_b),
        "repoB binary leaked into repoA doctor output: {doc}"
    );
    assert!(
        !doc_text.contains(repo_b.to_str().unwrap()),
        "repoB path leaked into repoA doctor output: {doc}"
    );

    let missing_warn = doc["missing_binary_warning"]
        .as_str()
        .expect("expected missing_binary_warning for repoA");
    assert!(missing_warn.contains(missing_a), "{missing_warn}");
    assert!(!missing_warn.contains(missing_b), "{missing_warn}");

    let defect_warn = doc["host_command_defect_warning"]
        .as_str()
        .expect("expected host_command_defect_warning for repoA Warp config");
    assert!(defect_warn.contains("warp-mcp.json"), "{defect_warn}");
    assert!(
        defect_warn.contains("devmap integrate warp"),
        "{defect_warn}"
    );

    let dup_warn = doc["duplicate_mcp_registration_warning"]
        .as_str()
        .expect("expected duplicate_mcp_registration_warning for repoA Warp + waylode");
    assert!(dup_warn.contains("warp"), "{dup_warn}");

    // Run `devmap --root <repoA> paths --json` from cwd = <repoB>.
    let paths = doctor_json(&["--root", root_a, "paths", "--json"], &repo_b, &home);
    let paths_text = paths.to_string();
    assert!(
        paths_text.contains(missing_a),
        "expected repoA binary in paths output: {paths}"
    );
    assert!(
        !paths_text.contains(missing_b),
        "repoB binary leaked into repoA paths output: {paths}"
    );
    let paths_dup = paths["duplicate_mcp_registration_warning"]
        .as_str()
        .expect("expected duplicate_mcp_registration_warning in paths output for repoA");
    assert!(paths_dup.contains("warp"), "{paths_dup}");
}

#[test]
fn warp_config_is_inventoried_checked_and_clean_when_valid() {
    let home = scratch("warp-home");
    let repo = scratch("warp-repo");
    let bindir = scratch("warp-bin");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let installed = bindir.join("devmap");
    place_binary(&installed);
    let installed = installed.canonicalize().unwrap();

    // Valid Warp config with absolute outside binary + waylode with NO_DEVMAP=1.
    put(
        &repo.join(".devcouncil/integrations/warp-mcp.json"),
        &serde_json::json!({
            "devmap": {
                "command": installed.to_str().unwrap(),
                "args": ["mcp", "--root", repo.to_str().unwrap()]
            },
            "waylode": {
                "command": "waylode-mcp",
                "env": { "WAYLODE_MCP_NO_DEVMAP": "1" }
            }
        })
        .to_string(),
    );

    let doc = doctor_json(&["--json", "doctor"], &repo, &home);
    assert!(
        doc["host_command_defect_warning"].is_null(),
        "valid Warp config should have no defect: {doc}"
    );
    assert!(
        doc["missing_binary_warning"].is_null(),
        "valid Warp config should have no missing binary: {doc}"
    );
    assert!(
        doc["duplicate_mcp_registration_warning"].is_null(),
        "WAYLODE_MCP_NO_DEVMAP=1 should suppress duplicate: {doc}"
    );

    let binaries = doc["binaries"].as_array().expect("binaries array");
    assert!(
        binaries.iter().any(|row| {
            row["source"]
                .as_str()
                .is_some_and(|s| s.contains(".devcouncil/integrations/warp-mcp.json"))
        }),
        "expected warp-mcp.json in binaries: {binaries:?}"
    );

    let pinned = doc["mcp_registrations"]["pinned"]
        .as_array()
        .expect("pinned array");
    assert!(
        pinned.iter().any(|row| row["host"] == "warp"),
        "expected warp host in mcp_registrations.pinned: {pinned:?}"
    );

    // Nonexistent binary in Warp config triggers missing_binary_warning.
    put(
        &repo.join(".devcouncil/integrations/warp-mcp.json"),
        &serde_json::json!({
            "devmap": { "command": "/nonexistent/warp/devmap", "args": ["mcp"] }
        })
        .to_string(),
    );
    let doc_missing = doctor_json(&["--json", "doctor"], &repo, &home);
    let missing_warn = doc_missing["missing_binary_warning"]
        .as_str()
        .expect("expected missing_binary_warning for Warp");
    assert!(
        missing_warn.contains("/nonexistent/warp/devmap"),
        "{missing_warn}"
    );
}

#[test]
fn codex_plugin_hooks_trigger_host_command_defect_warning() {
    let home = scratch("codex-hook-home");
    let repo = scratch("codex-hook-repo");
    let bindir = scratch("codex-hook-bin");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let installed = bindir.join("devmap");
    place_binary(&installed);
    let installed = installed.canonicalize().unwrap();

    // Relative command in .codex-plugin/hooks/hooks.json -> defect.
    put(
        &repo.join(".codex-plugin/hooks/hooks.json"),
        &serde_json::json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "Edit|Write",
                        "hooks": [
                            { "type": "command", "command": "./devmap hook post-tool-use" }
                        ]
                    }
                ]
            }
        })
        .to_string(),
    );
    let doc = doctor_json(&["--json", "doctor"], &repo, &home);
    let warning = doc["host_command_defect_warning"]
        .as_str()
        .expect("expected host_command_defect_warning for Codex hook");
    assert!(
        warning.contains(".codex-plugin/hooks/hooks.json"),
        "{warning}"
    );
    assert!(warning.contains("relative"), "{warning}");

    // In-repo absolute path -> defect.
    put(
        &repo.join(".codex-plugin/hooks/hooks.json"),
        &serde_json::json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "Edit|Write",
                        "hooks": [
                            { "type": "command", "command": format!("{} hook post-tool-use", repo.join("devmap").display()) }
                        ]
                    }
                ]
            }
        })
        .to_string(),
    );
    let doc_inrepo = doctor_json(&["--json", "doctor"], &repo, &home);
    let warning_inrepo = doc_inrepo["host_command_defect_warning"]
        .as_str()
        .expect("expected host_command_defect_warning for in-repo Codex hook");
    assert!(
        warning_inrepo.contains("inside the repository"),
        "{warning_inrepo}"
    );

    // Outside absolute path -> clean.
    put(
        &repo.join(".codex-plugin/hooks/hooks.json"),
        &serde_json::json!({
            "hooks": {
                "PostToolUse": [
                    {
                        "matcher": "Edit|Write",
                        "hooks": [
                            { "type": "command", "command": format!("{} hook post-tool-use", installed.display()) }
                        ]
                    }
                ]
            }
        })
        .to_string(),
    );
    let doc_clean = doctor_json(&["--json", "doctor"], &repo, &home);
    assert!(
        doc_clean["host_command_defect_warning"].is_null(),
        "valid Codex hook should be clean: {doc_clean}"
    );
}

#[test]
fn opencode_plugin_is_checked_and_fails_closed() {
    let home = scratch("opencode-plugin-home");
    let repo = scratch("opencode-plugin-repo");
    let bindir = scratch("opencode-plugin-bin");
    std::fs::create_dir_all(repo.join(".git")).unwrap();

    let installed = bindir.join("devmap");
    place_binary(&installed);
    let installed = installed.canonicalize().unwrap();

    let plugin = repo.join(".devcouncil/integrations/opencode_devmap_plugin.mjs");
    let legacy_plugin = repo.join(".devmap/integrations/opencode_devmap_plugin.mjs");

    // 1. Relative executable in .devcouncil/integrations/opencode_devmap_plugin.mjs -> defect.
    put(
        &plugin,
        r#"import { spawnSync } from "node:child_process";
export const DevMapOpenCodeHook = async () => ({
  "tool.execute.after": async () => {
    spawnSync("./devmap", ["hook", "post-tool-use"]);
  },
});
"#,
    );
    let doc = doctor_json(&["--json", "doctor"], &repo, &home);
    let warning = doc["host_command_defect_warning"]
        .as_str()
        .expect("expected host_command_defect_warning for relative OpenCode plugin");
    assert!(warning.contains("opencode_devmap_plugin.mjs"), "{warning}");
    assert!(warning.contains("relative"), "{warning}");

    // 2. Malformed / dynamic spawnSync call -> fails closed with "could not check".
    put(
        &plugin,
        r#"import { spawnSync } from "node:child_process";
export const DevMapOpenCodeHook = async () => ({
  "tool.execute.after": async () => {
    spawnSync(process.env.DEVMAP_BIN, ["hook", "post-tool-use"]);
  },
});
"#,
    );
    let doc_malformed = doctor_json(&["--json", "doctor"], &repo, &home);
    let warn_malformed = doc_malformed["host_command_defect_warning"]
        .as_str()
        .expect("malformed OpenCode plugin must fail closed");
    assert!(
        warn_malformed.contains("could not check"),
        "{warn_malformed}"
    );

    // 3. Clean outside absolute path in .devcouncil plugin, plus in-repo path in legacy .devmap plugin.
    put(
        &plugin,
        &format!(
            r#"import {{ spawnSync }} from "node:child_process";
export const DevMapOpenCodeHook = async () => ({{
  "tool.execute.after": async () => {{
    spawnSync({}, ["hook", "post-tool-use"]);
  }},
}});
"#,
            serde_json::to_string(installed.to_str().unwrap()).unwrap()
        ),
    );
    let doc_clean = doctor_json(&["--json", "doctor"], &repo, &home);
    assert!(
        doc_clean["host_command_defect_warning"].is_null(),
        "valid OpenCode plugin should be clean: {doc_clean}"
    );

    put(
        &legacy_plugin,
        &format!(
            r#"import {{ spawnSync }} from "node:child_process";
spawnSync({}, ["hook", "post-tool-use"]);
"#,
            serde_json::to_string(repo.join("devmap").to_str().unwrap()).unwrap()
        ),
    );
    let doc_legacy = doctor_json(&["--json", "doctor"], &repo, &home);
    let warn_legacy = doc_legacy["host_command_defect_warning"]
        .as_str()
        .expect("legacy .devmap OpenCode plugin with in-repo path must trigger warning");
    assert!(warn_legacy.contains(".devmap"), "{warn_legacy}");
    assert!(
        warn_legacy.contains("inside the repository"),
        "{warn_legacy}"
    );
}

#[test]
fn doctor_resolves_project_relative_commands_against_root_not_cwd() {
    let home = scratch("rel-cmd-home");
    let repo_a = scratch("rel-cmd-a");
    let repo_b = scratch("rel-cmd-b");
    std::fs::create_dir_all(repo_a.join(".git")).unwrap();
    std::fs::create_dir_all(repo_b.join(".git")).unwrap();

    // repo_b has a `./devmap` binary, repo_a does NOT; repo_a/.mcp.json points to `./devmap`.
    place_binary(&repo_b.join("devmap"));
    put(
        &repo_a.join(".mcp.json"),
        r#"{"mcpServers":{"devmap":{"command":"./devmap","args":["mcp"]}}}"#,
    );

    let root_a = repo_a.to_str().unwrap();
    let doc = doctor_json(&["--root", root_a, "--json", "doctor"], &repo_b, &home);
    let bins = doc["binaries"].as_array().expect("binaries array");
    let repo_b_bin = repo_b.join("devmap").canonicalize().unwrap();
    let repo_b_str = repo_b_bin.to_str().unwrap();
    assert!(
        !bins.iter().any(|b| b["path"].as_str() == Some(repo_b_str)),
        "inventory must not resolve repo_a's ./devmap against cwd repo_b: {bins:?}"
    );
    let repo_a_entry = bins
        .iter()
        .find(|b| b["source"].as_str() == Some(".mcp.json"))
        .expect("expected .mcp.json entry in binaries");
    assert_eq!(repo_a_entry["exists"], serde_json::json!(false));
    assert!(
        doc["missing_binary_warning"].is_string(),
        "expected missing_binary_warning for repo_a's nonexistent ./devmap: {doc}"
    );
}

#[test]
fn doctor_opencode_plugin_handles_templates_escapes_and_regex_literals() {
    let home = scratch("opencode-edge-home");
    let repo = scratch("opencode-edge-repo");
    let installed_dir = scratch("opencode-edge-bin");
    let installed = installed_dir.join("devmap");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    place_binary(&installed);
    let installed = installed.canonicalize().unwrap();
    let installed_json = serde_json::to_string(installed.to_str().unwrap()).unwrap();

    let plugin = repo.join(".devcouncil/integrations/opencode_devmap_plugin.mjs");

    // 1. Defective spawnSync inside a template-literal interpolation must be caught.
    put(
        &plugin,
        &format!(
            r#"import {{ spawnSync }} from "node:child_process";
spawnSync({installed_json}, ["hook", "post-tool-use"]);
const msg = `result: ${{spawnSync("./devmap", ["hook", "post-tool-use"])}}`;
"#
        ),
    );
    let doc_tpl = doctor_json(&["--json", "doctor"], &repo, &home);
    let warn_tpl = doc_tpl["host_command_defect_warning"]
        .as_str()
        .expect("spawnSync inside template interpolation must be checked");
    assert!(warn_tpl.contains("relative"), "{warn_tpl}");

    // 2. Unicode/hex-escaped `devmap` in single- and double-quoted strings must be decoded and caught.
    put(
        &plugin,
        r#"import { spawnSync } from "node:child_process";
spawnSync('./\u0064evmap', ["hook", "post-tool-use"]);
spawnSync("./\x64\u{65}vmap", ["hook", "post-tool-use"]);
"#,
    );
    let doc_esc = doctor_json(&["--json", "doctor"], &repo, &home);
    let warn_esc = doc_esc["host_command_defect_warning"]
        .as_str()
        .expect("escaped devmap executable must trigger defect warning");
    assert!(warn_esc.contains("relative"), "{warn_esc}");

    // 3. Regex literal containing spawnSync("./devmap") must not cause a false warning.
    put(
        &plugin,
        &format!(
            r#"import {{ spawnSync }} from "node:child_process";
const pattern = /spawnSync\("\.\/devmap"\)/g;
spawnSync({installed_json}, ["hook", "post-tool-use"]);
"#
        ),
    );
    let doc_regex = doctor_json(&["--json", "doctor"], &repo, &home);
    assert!(
        doc_regex["host_command_defect_warning"].is_null(),
        "regex literal must not produce a false host_command_defect_warning: {doc_regex}"
    );
}
