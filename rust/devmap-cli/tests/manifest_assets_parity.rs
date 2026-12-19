//! Verifies that checked-in DevMap skills and Antigravity MCP configs stay in
//! sync with the canonical manifest (`protocols/devmap/tools.v1.json`) and
//! `scripts/gen-agent-assets.mjs --check`.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repository root")
}

fn load_manifest(root: &Path) -> Value {
    let raw = std::fs::read_to_string(root.join("protocols/devmap/tools.v1.json"))
        .expect("read protocols/devmap/tools.v1.json");
    serde_json::from_str(&raw).expect("parse protocols/devmap/tools.v1.json")
}

#[test]
fn devmap_skill_lists_every_core_tool_and_avoids_mandatory_status_preflight() {
    let root = repo_root();
    let manifest = load_manifest(&root);
    let skill = std::fs::read_to_string(root.join("rust/devmap-cli/skills/devmap/SKILL.md"))
        .expect("read devmap/SKILL.md");

    let core_tools: Vec<&str> = manifest["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter(|t| {
            t["profiles"]
                .as_array()
                .is_some_and(|ps| ps.iter().any(|p| p.as_str() == Some("core")))
        })
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();
    assert_eq!(core_tools.len(), 11, "expected 11 core tools in manifest");
    for tool in &core_tools {
        assert!(
            skill.contains(&format!("`{tool}`")),
            "rust/devmap-cli/skills/devmap/SKILL.md omits core tool `{tool}`"
        );
    }

    for skill_name in [
        "devmap",
        "devmap-debugging",
        "devmap-exploring",
        "devmap-impact",
        "devmap-refactoring",
    ] {
        let text = std::fs::read_to_string(
            root.join("rust/devmap-cli/skills")
                .join(skill_name)
                .join("SKILL.md"),
        )
        .expect("read skill");
        assert!(
            !text.contains(
                "Resolve this checkout with `devmap paths --json`, then check `devmap status --json`"
            ),
            "{skill_name}/SKILL.md still mandates the 27 KB `devmap status --json` pre-flight"
        );
    }
}

#[test]
fn debugging_and_impact_skills_route_literals_regressions_and_namesakes() {
    let root = repo_root();
    let debugging =
        std::fs::read_to_string(root.join("rust/devmap-cli/skills/devmap-debugging/SKILL.md"))
            .expect("read devmap-debugging/SKILL.md");
    for needle in [
        "devmap literals",
        "`devmap_literals`",
        "devmap suspects",
        "`devmap_suspects`",
        "devmap blast --since",
        "`devmap_blast`",
        "unresolved_namesakes",
    ] {
        assert!(
            debugging.contains(needle),
            "devmap-debugging/SKILL.md missing `{needle}`"
        );
    }

    let impact =
        std::fs::read_to_string(root.join("rust/devmap-cli/skills/devmap-impact/SKILL.md"))
            .expect("read devmap-impact/SKILL.md");
    for needle in [
        "`devmap_impact`",
        "`devmap_affected_tests`",
        "`devmap_blast`",
        "`devmap_preview`",
        "unresolved_namesakes",
    ] {
        assert!(
            impact.contains(needle),
            "devmap-impact/SKILL.md missing `{needle}`"
        );
    }
}

#[test]
fn antigravity_mcp_config_lists_every_manifest_devmap_tool() {
    let root = repo_root();
    let manifest = load_manifest(&root);
    let expected: Vec<&str> = manifest["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();

    let cfg_raw = std::fs::read_to_string(root.join("antigravity/config/mcp_config.json"))
        .expect("read antigravity/config/mcp_config.json");
    let cfg: Value =
        serde_json::from_str(&cfg_raw).expect("parse antigravity/config/mcp_config.json");
    let actual: Vec<&str> = cfg["mcpServers"]["devmap"]["tools"]
        .as_array()
        .expect("mcpServers.devmap.tools array")
        .iter()
        .map(|v| v.as_str().expect("tool string"))
        .collect();

    assert_eq!(
        actual, expected,
        "antigravity/config/mcp_config.json devmap.tools drifted from protocols/devmap/tools.v1.json"
    );
}

#[test]
fn generator_check_mode_reports_zero_drift() {
    if !Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }
    let root = repo_root();
    let output = Command::new("node")
        .args(["scripts/gen-agent-assets.mjs", "--check"])
        .current_dir(&root)
        .output()
        .expect("run gen-agent-assets.mjs --check");
    assert!(
        output.status.success(),
        "gen-agent-assets.mjs --check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn agent_reference_and_cursor_rule_avoid_mandatory_status_preflight_and_name_summary() {
    let map = serde_json::json!({
        "files": [],
        "subsystems": []
    });
    let reference = devmap_query::guides::agent_reference_text(
        &map,
        ".devmap/codeintel/repo_map.json",
        ".devmap/codeintel/code_graph.json",
        ".devmap/codeintel/devmap.sqlite",
    );
    let cursor_rule = devmap_query::guides::cursor_rule_text(".devmap/codeintel/repo_map.json");

    for (label, text) in [
        ("agent_reference_text", &reference),
        ("cursor_rule_text", &cursor_rule),
    ] {
        assert!(
            !text.contains("Run `devmap paths --json` and `devmap status --json` first"),
            "{label} still mandates running paths --json and status --json first:\n{text}"
        );
        assert!(
            !text.contains(
                "Run `devmap paths --json` and `devmap status --json` before relying on graph answers"
            ),
            "{label} still mandates running paths --json and status --json before querying:\n{text}"
        );
        assert!(
            text.contains("Query directly first"),
            "{label} should instruct agents to query directly first:\n{text}"
        );
        assert!(
            text.contains("devmap status --summary"),
            "{label} must reference `devmap status --summary` for quick checks:\n{text}"
        );
    }
}

#[test]
fn antigravity_integrate_matches_sidecar_manifest_and_syncs_user_skills() {
    let root = repo_root();
    let static_sidecar: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("antigravity/sidecars/devmap/sidecar.json"))
            .expect("read antigravity/sidecars/devmap/sidecar.json"),
    )
    .expect("parse sidecar.json");
    let static_mcp: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("antigravity/config/mcp_config.json"))
            .expect("read antigravity/config/mcp_config.json"),
    )
    .expect("parse mcp_config.json");

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let temp = std::env::temp_dir().join(format!(
        "devmap-parity-antigravity-{}-{stamp}",
        std::process::id()
    ));
    let home = temp.join("home");
    let project = temp.join("project");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&project).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args([
            "--json",
            "integrate",
            "antigravity",
            "--project-root",
            project.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .output()
        .expect("run devmap integrate antigravity");
    assert!(
        output.status.success(),
        "devmap integrate antigravity failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let expected_url = &static_mcp["mcpServers"]["devmap"]["url"];
    let expected_transport = &static_mcp["mcpServers"]["devmap"]["transport"];
    let expected_fallback = &static_mcp["mcpServers"]["devmap"]["fallback_transport"];

    for mcp_path in [
        project.join(".agents/mcp_config.json"),
        home.join(".gemini/config/mcp_config.json"),
    ] {
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(&mcp_path).expect("read generated mcp_config.json"),
        )
        .expect("parse generated mcp_config.json");
        assert_eq!(&doc["mcpServers"]["devmap"]["url"], expected_url);
        assert_eq!(
            &doc["mcpServers"]["devmap"]["transport"],
            expected_transport
        );
        assert_eq!(
            &doc["mcpServers"]["devmap"]["fallback_transport"],
            expected_fallback
        );
    }

    for sidecar_path in [
        project.join(".agents/sidecars/devmap/sidecar.json"),
        home.join(".gemini/antigravity/sidecars/devmap/sidecar.json"),
    ] {
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(&sidecar_path).expect("read installed sidecar.json"),
        )
        .expect("parse installed sidecar.json");
        assert_eq!(doc["args"], static_sidecar["args"]);
        assert_eq!(doc["display_name"], static_sidecar["display_name"]);
        assert_eq!(doc["has_web_ui"], static_sidecar["has_web_ui"]);
        assert_eq!(doc["ui_config"], static_sidecar["ui_config"]);
    }

    for skill_name in [
        "devmap",
        "devmap-debugging",
        "devmap-exploring",
        "devmap-impact",
        "devmap-refactoring",
    ] {
        assert!(
            home.join(".gemini/antigravity/skills")
                .join(skill_name)
                .join("SKILL.md")
                .is_file(),
            "missing user-level Antigravity skill {skill_name}"
        );
    }

    let _ = std::fs::remove_dir_all(&temp);
}
