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
fn guides_and_cursor_rule_avoid_mandatory_status_preflight_and_name_summary() {
    let reference = devmap_query::guides::agent_reference_text(
        &serde_json::json!({}),
        ".devcouncil/codeintel/repo_map.json",
        ".devcouncil/codeintel/code_graph.json",
        ".devcouncil/codeintel/devmap.sqlite",
    );
    let cursor_rule = devmap_query::guides::cursor_rule_text(".devcouncil/codeintel/repo_map.json");

    for (label, text) in [
        ("agent_reference_text", &reference),
        ("cursor_rule_text", &cursor_rule),
    ] {
        assert!(
            !text.contains("Run `devmap paths --json` and `devmap status --json` first"),
            "{label} still mandates `devmap paths --json` and `devmap status --json` first"
        );
        assert!(
            !text.contains(
                "Run `devmap paths --json` and `devmap status --json` before relying on graph answers"
            ),
            "{label} still mandates `devmap paths --json` and `devmap status --json` before querying"
        );
        assert!(
            text.contains("devmap status --summary"),
            "{label} must recommend `devmap status --summary` for quick index checks"
        );
    }
}

#[test]
fn antigravity_configs_default_to_stdio_and_align_skill_paths() {
    let root = repo_root();

    // 1. antigravity/config/mcp_config.json
    let json_raw = std::fs::read_to_string(root.join("antigravity/config/mcp_config.json"))
        .expect("read antigravity/config/mcp_config.json");
    let json_cfg: Value =
        serde_json::from_str(&json_raw).expect("parse antigravity/config/mcp_config.json");
    let devmap_json = &json_cfg["mcpServers"]["devmap"];
    assert_eq!(
        devmap_json["transport"].as_str(),
        Some("stdio"),
        "antigravity/config/mcp_config.json must default devmap to stdio transport"
    );
    assert!(
        devmap_json.get("url").is_none(),
        "antigravity/config/mcp_config.json devmap must not point at an unstarted HTTP URL by default"
    );
    assert!(
        devmap_json.get("fallback_transport").is_none(),
        "antigravity/config/mcp_config.json devmap should not need fallback_transport when stdio is default"
    );

    // 2. antigravity/config/mcp_config.yaml
    let yaml_raw = std::fs::read_to_string(root.join("antigravity/config/mcp_config.yaml"))
        .expect("read antigravity/config/mcp_config.yaml");
    let mut in_devmap = false;
    let mut devmap_yaml_lines = Vec::new();
    for line in yaml_raw.lines() {
        if line.starts_with("  devmap:") {
            in_devmap = true;
            continue;
        }
        if in_devmap
            && line.starts_with("  ")
            && !line.starts_with("    ")
            && !line.trim().is_empty()
        {
            break;
        }
        if in_devmap {
            devmap_yaml_lines.push(line.trim());
        }
    }
    assert!(
        devmap_yaml_lines.contains(&"transport: stdio"),
        "antigravity/config/mcp_config.yaml must default devmap to `transport: stdio`"
    );
    assert!(
        !devmap_yaml_lines.contains(&"transport: http"),
        "antigravity/config/mcp_config.yaml must not default devmap to `transport: http`"
    );
    assert!(
        !devmap_yaml_lines
            .iter()
            .any(|l| l.starts_with("url:") || l.starts_with("fallback_transport:")),
        "antigravity/config/mcp_config.yaml devmap block should not set url or fallback_transport by default"
    );

    // 3. antigravity/config/agent_config.py
    let py_raw = std::fs::read_to_string(root.join("antigravity/config/agent_config.py"))
        .expect("read antigravity/config/agent_config.py");
    assert!(
        py_raw.contains("use_http_for_devmap: bool = False"),
        "antigravity/config/agent_config.py must default use_http_for_devmap to False"
    );
    assert!(
        py_raw.contains(r#"os.path.join(ws, ".agents", "skills")"#),
        "antigravity/config/agent_config.py must include .agents/skills matching Host::Antigravity"
    );
    assert!(
        !py_raw.contains("~/.gemini/antigravity/skills"),
        "antigravity/config/agent_config.py must align skill paths with Host::Antigravity (.agents/skills only)"
    );

    // 4. Sidecar config stays intact for explicit opt-in HTTP users.
    let sidecar_raw =
        std::fs::read_to_string(root.join("antigravity/sidecars/devmap/sidecar.json"))
            .expect("read antigravity/sidecars/devmap/sidecar.json");
    let sidecar: Value =
        serde_json::from_str(&sidecar_raw).expect("parse antigravity/sidecars/devmap/sidecar.json");
    assert_eq!(sidecar["command"].as_str(), Some("devmap"));
    assert!(
        sidecar["args"]
            .as_array()
            .is_some_and(|args| args.iter().any(|a| a.as_str() == Some("127.0.0.1:9095"))),
        "antigravity/sidecars/devmap/sidecar.json must remain intact for opt-in HTTP sidecar users"
    );
}
