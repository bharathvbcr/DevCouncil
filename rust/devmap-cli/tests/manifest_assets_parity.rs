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
fn antigravity_mcp_config_declares_only_core_tools_when_default_launch_omits_tools_all() {
    let root = repo_root();
    let manifest = load_manifest(&root);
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
    let all_tools: Vec<&str> = manifest["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .collect();

    let cfg_raw = std::fs::read_to_string(root.join("antigravity/config/mcp_config.json"))
        .expect("read antigravity/config/mcp_config.json");
    let cfg: Value =
        serde_json::from_str(&cfg_raw).expect("parse antigravity/config/mcp_config.json");
    let devmap_cfg = &cfg["mcpServers"]["devmap"];
    let args: Vec<&str> = devmap_cfg["args"]
        .as_array()
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let has_tools_all_arg = args.windows(2).any(|w| w[0] == "--tools" && w[1] == "all")
        || args.contains(&"--tools=all");
    let has_tools_all_env = devmap_cfg["env"]["DEVMAP_MCP_TOOLS"].as_str() == Some("all");

    let actual: Vec<&str> = devmap_cfg["tools"]
        .as_array()
        .expect("mcpServers.devmap.tools array")
        .iter()
        .map(|v| v.as_str().expect("tool string"))
        .collect();

    if has_tools_all_arg || has_tools_all_env {
        assert_eq!(
            actual, all_tools,
            "antigravity/config/mcp_config.json with --tools all must list all manifest tools"
        );
    } else {
        assert_eq!(
            actual, core_tools,
            "antigravity/config/mcp_config.json launches default `devmap mcp` without `--tools all` \
             or `DEVMAP_MCP_TOOLS=all`, so it must declare only the 11 `core` tools"
        );
    }
}

#[test]
fn devmap_skill_and_claude_subagents_qualify_non_core_mcp_tools() {
    let root = repo_root();
    let manifest = load_manifest(&root);
    let core_tools: std::collections::HashSet<&str> = manifest["tools"]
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
    let non_core_tools: Vec<&str> = manifest["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().expect("tool name"))
        .filter(|name| !core_tools.contains(name))
        .collect();

    // 1. rust/devmap-cli/skills/devmap/SKILL.md:
    //    - Must attribute the 11-tool default to standalone `devmap mcp` as well as the plugin.
    //    - Every table row naming a non-core MCP tool must carry a CLI or `--tools all` qualifier.
    let skill = std::fs::read_to_string(root.join("rust/devmap-cli/skills/devmap/SKILL.md"))
        .expect("read devmap/SKILL.md");
    assert!(
        skill.contains("Both standalone `devmap mcp` and the Dev Map plugin default to the 11 `core` MCP tools"),
        "devmap/SKILL.md must attribute the 11-tool core default to standalone `devmap mcp` as well as the plugin"
    );
    for line in skill.lines() {
        if !line.starts_with('|') {
            continue;
        }
        let cols: Vec<&str> = line.split('|').collect();
        if cols.len() < 4 {
            continue;
        }
        let mcp_col = cols[3];
        for tool in &non_core_tools {
            if mcp_col.contains(&format!("`{tool}`")) {
                assert!(
                    mcp_col.contains("CLI") || mcp_col.contains("--tools all"),
                    "devmap/SKILL.md MCP column advertises non-core `{tool}` without a CLI or `--tools all` qualifier: {line}"
                );
            }
        }
    }

    // 2. .claude/agents/devcouncil-*.md:
    //    - YAML frontmatter `tools:` allowlist must not grant unserved non-core `devmap_*` tools.
    //    - Any non-core `devmap_*` tool mentioned in the body must appear on a line with a CLI
    //      or `--tools all` / `DEVMAP_MCP_TOOLS=all` qualifier.
    for agent in [
        "devcouncil-implementer.md",
        "devcouncil-verifier.md",
        "devcouncil-reviewer.md",
    ] {
        let rel = format!(".claude/agents/{agent}");
        let content = std::fs::read_to_string(root.join(&rel)).expect("read subagent prompt");
        let rest = content
            .strip_prefix("---\n")
            .expect("YAML frontmatter opening");
        let (frontmatter, body) = rest
            .split_once("\n---\n")
            .expect("YAML frontmatter closing");

        let granted_tools: std::collections::HashSet<&str> = frontmatter
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|tok| !tok.is_empty())
            .collect();
        for tool in &non_core_tools {
            let suffix = format!("__{tool}");
            let matched = granted_tools
                .iter()
                .find(|tok| **tok == *tool || tok.ends_with(&suffix));
            assert!(
                matched.is_none(),
                "{rel} frontmatter allowlists unserved non-core MCP tool `{tool}` via `{}`",
                matched.unwrap()
            );
        }
        for line in body.lines() {
            for tool in &non_core_tools {
                if line.contains(&format!("`{tool}`")) {
                    assert!(
                        line.contains("--tools all")
                            || line.contains("DEVMAP_MCP_TOOLS=all")
                            || line.contains("CLI"),
                        "{rel} mentions non-core MCP tool `{tool}` without a CLI or `--tools all` qualifier:\n{line}"
                    );
                }
            }
        }
    }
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

    // The project sidecar names its repository, because Antigravity need not
    // start it there; after that it is the static manifest. The user sidecar
    // serves whichever repository it is started in and is the manifest exactly.
    let canonical_project = project.canonicalize().unwrap();
    let pinned_root = ["--root", canonical_project.to_str().unwrap()];
    for (sidecar_path, root_args) in [
        (
            project.join(".agents/sidecars/devmap/sidecar.json"),
            &pinned_root[..],
        ),
        (
            home.join(".gemini/antigravity/sidecars/devmap/sidecar.json"),
            &[][..],
        ),
    ] {
        let doc: Value = serde_json::from_str(
            &std::fs::read_to_string(&sidecar_path).expect("read installed sidecar.json"),
        )
        .expect("parse installed sidecar.json");
        let args = doc["args"].as_array().expect("sidecar args");
        let (root, rest) = args.split_at(root_args.len());
        assert_eq!(root, root_args, "{}", sidecar_path.display());
        assert_eq!(rest, static_sidecar["args"].as_array().unwrap());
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
