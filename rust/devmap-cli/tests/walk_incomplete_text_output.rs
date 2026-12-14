//! Default text output for `devmap search`, non-evidence `devmap ask`, and
//! `devmap explore` prints every `walk_incomplete` warning and `Unavailable`
//! edge status that `--json` reports, while clean repositories stay quiet.

use std::path::{Path, PathBuf};
use std::process::Command;

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-walk-incomplete-text-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn run_text(root: &Path, args: &[&str]) -> String {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    assert!(
        out.status.success(),
        "devmap {args:?} failed ({}):\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn run_json(root: &Path, args: &[&str]) -> serde_json::Value {
    let stdout = run_text(root, args);
    serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("devmap {args:?} stdout is not JSON ({error}): {stdout}"))
}

fn write_partial_parse_repo(root: &Path) {
    std::fs::create_dir_all(root.join("contexts")).unwrap();
    std::fs::write(
        root.join("contexts/session.ts"),
        "export function readSession() {\n  return 1;\n}\n",
    )
    .unwrap();
    // Unclosed type literal triggers a partial_parse coverage gap.
    std::fs::write(
        root.join("contexts/AuthContext.tsx"),
        "import { readSession } from './session';\n\
         type R<T> = { a: T;\n\
         export function AuthProvider() { return null; }\n\
         export function useAuth() { return readSession(); }\n",
    )
    .unwrap();
}

#[test]
fn search_and_ask_emit_walk_incomplete_on_partial_parse_and_stay_quiet_when_clean() {
    let partial = scratch("search-partial");
    write_partial_parse_repo(&partial);
    let _ = run_json(&partial, &["--json", "build", "."]);

    let search_json = run_json(&partial, &["--json", "search", "readSession"]);
    let full_reason = search_json["walk_incomplete"]
        .as_str()
        .expect("partial-parse search carries walk_incomplete in JSON");

    // Default text mode with a hit prints a compact warning pointing to --verbose / --json.
    let search_text = run_text(&partial, &["search", "readSession"]);
    assert!(search_text.contains("readSession"), "{search_text}");
    assert!(search_text.contains("warning: "), "{search_text}");
    assert!(
        search_text.contains("--verbose") && search_text.contains("--json"),
        "{search_text}"
    );

    // Verbose text mode prints the full walk_incomplete reason.
    let search_verbose = run_text(&partial, &["--verbose", "search", "readSession"]);
    assert!(
        search_verbose.contains(&format!("warning: {full_reason}")),
        "verbose search must keep full reason:\n{search_verbose}"
    );

    // Empty search items with walk_incomplete must still print the warning, not empty output.
    let miss_text = run_text(&partial, &["search", "nonexistentSymbolXyz"]);
    assert!(
        miss_text.contains("warning: "),
        "empty search over partial corpus must emit warning: {miss_text:?}"
    );

    // Non-evidence `devmap ask` routes through emit_search and must emit the warning too.
    let ask_text = run_text(&partial, &["ask", "readSession"]);
    assert!(
        ask_text.contains("warning: "),
        "non-evidence ask over partial corpus must emit warning:\n{ask_text}"
    );
    let ask_verbose = run_text(&partial, &["--verbose", "ask", "readSession"]);
    assert!(
        ask_verbose.contains("ERROR/MISSING"),
        "verbose ask must keep full partial-parse detail:\n{ask_verbose}"
    );

    // Clean repository emits no warning lines for search or ask.
    let clean = scratch("search-clean");
    std::fs::write(
        clean.join("session.ts"),
        "export function readSession() {\n  return 1;\n}\n",
    )
    .unwrap();
    let _ = run_json(&clean, &["--json", "build", "."]);

    let clean_search = run_text(&clean, &["search", "readSession"]);
    assert!(clean_search.contains("readSession"), "{clean_search}");
    assert!(
        !clean_search.contains("warning:"),
        "clean search must not emit warnings:\n{clean_search}"
    );
    let clean_ask = run_text(&clean, &["ask", "readSession"]);
    assert!(
        !clean_ask.contains("warning:"),
        "clean ask must not emit warnings:\n{clean_ask}"
    );

    let _ = std::fs::remove_dir_all(&partial);
    let _ = std::fs::remove_dir_all(&clean);
}

#[test]
fn explore_emits_definition_caller_callee_and_unavailable_warnings() {
    // 1. Partial-parse repo: definitions.walk_incomplete is printed without repeating
    // the corpus-level caveat on callers/callees.
    let partial = scratch("explore-partial");
    write_partial_parse_repo(&partial);
    let _ = run_json(&partial, &["--json", "build", "."]);

    let partial_json = run_json(&partial, &["--json", "explore", "readSession"]);
    assert!(
        partial_json["definitions"]["walk_incomplete"].is_string(),
        "explore definitions should carry walk_incomplete: {partial_json}"
    );
    let partial_text = run_text(&partial, &["explore", "readSession"]);
    assert!(
        partial_text.contains("warning: the corpus behind this answer"),
        "explore must print definitions.walk_incomplete:\n{partial_text}"
    );
    assert!(
        !partial_text.contains("warning: callers: the analysis is partial"),
        "explore must not repeat corpus-level gap on callers:\n{partial_text}"
    );
    assert!(
        !partial_text.contains("warning: callees: the analysis is partial"),
        "explore must not repeat corpus-level gap on callees:\n{partial_text}"
    );

    // 2. Multi-hop call chain: depth-1 callers/callees stop early and print
    // prefixed warnings without misleadingly suggesting `--depth`.
    let chain = scratch("explore-chain");
    std::fs::write(
        chain.join("chain.ts"),
        "export function step4() { return 1; }\n\
         export function step3() { return step4(); }\n\
         export function step2() { return step3(); }\n\
         export function step1() { return step2(); }\n\
         export function step0() { return step1(); }\n",
    )
    .unwrap();
    let _ = run_json(&chain, &["--json", "build", "."]);

    let chain_json = run_json(&chain, &["--json", "explore", "step2"]);
    assert!(
        chain_json["definitions"]["items"][0]["callers"]["walk_incomplete"].is_string(),
        "depth-1 callers should stop early on a 2+ hop caller chain: {chain_json}"
    );
    assert!(
        chain_json["definitions"]["items"][0]["callees"]["walk_incomplete"].is_string(),
        "depth-1 callees should stop early on a 2+ hop callee chain: {chain_json}"
    );
    let chain_text = run_text(&chain, &["explore", "step2"]);
    let caller_warn = chain_text
        .lines()
        .find(|line| line.starts_with("warning: callers:"))
        .unwrap_or_else(|| panic!("expected callers warning in:\n{chain_text}"));
    let callee_warn = chain_text
        .lines()
        .find(|line| line.starts_with("warning: callees:"))
        .unwrap_or_else(|| panic!("expected callees warning in:\n{chain_text}"));
    assert!(
        !caller_warn.contains("--depth"),
        "callers warning must not suggest --depth: {caller_warn}"
    );
    assert!(
        !callee_warn.contains("--depth"),
        "callees warning must not suggest --depth: {callee_warn}"
    );

    // 3. Call-blind file (Terraform): callers/callees are Unavailable and must
    // print an unavailable label instead of `0 of 0`.
    let blind = scratch("explore-blind");
    std::fs::write(
        blind.join("main.tf"),
        "resource \"aws_s3_bucket\" \"data_bucket\" {\n  bucket = \"example\"\n}\n",
    )
    .unwrap();
    let _ = run_json(&blind, &["--json", "build", "."]);

    let blind_json = run_json(&blind, &["--json", "explore", "data_bucket"]);
    assert!(
        blind_json["definitions"]["items"][0]["callers"]["resolution"]["Unavailable"]["reason"]
            .is_string(),
        "call-blind resource should have unavailable callers: {blind_json}"
    );
    let blind_text = run_text(&blind, &["explore", "data_bucket"]);
    let edge_line = blind_text
        .lines()
        .find(|line| line.trim_start().starts_with("callers:"))
        .unwrap_or_else(|| panic!("expected callers summary line in:\n{blind_text}"));
    assert!(
        edge_line.contains("callers: unavailable (")
            && edge_line.contains("callees: unavailable ("),
        "unavailable edges must not render as 0 of 0: {edge_line}"
    );
    assert!(
        !edge_line.contains("0 of 0"),
        "unavailable edges must not render as 0 of 0: {edge_line}"
    );

    // 4. Clean 1-hop repository: no warnings or unavailable labels.
    let clean = scratch("explore-clean");
    std::fs::write(
        clean.join("clean.ts"),
        "export function leaf() { return 1; }\n\
         export function caller() { return leaf(); }\n",
    )
    .unwrap();
    let _ = run_json(&clean, &["--json", "build", "."]);

    let clean_text = run_text(&clean, &["explore", "leaf"]);
    assert!(clean_text.contains("callers: 1 of 1"), "{clean_text}");
    assert!(clean_text.contains("callees: 0 of 0"), "{clean_text}");
    assert!(
        !clean_text.contains("warning:") && !clean_text.contains("unavailable"),
        "clean explore must not print extra warnings:\n{clean_text}"
    );

    let _ = std::fs::remove_dir_all(&partial);
    let _ = std::fs::remove_dir_all(&chain);
    let _ = std::fs::remove_dir_all(&blind);
    let _ = std::fs::remove_dir_all(&clean);
}

#[test]
fn cypher_routes_and_api_impact_emit_walk_incomplete_and_cypher_confidence() {
    let partial = scratch("cypher-routes-partial");
    write_partial_parse_repo(&partial);
    std::fs::write(
        partial.join("server.js"),
        "import express from 'express';\n\
         const app = express();\n\
         function helper() { return { ok: true }; }\n\
         function listItems(req, res) { return res.json(helper()); }\n\
         app.get('/api/items', listItems);\n",
    )
    .unwrap();
    let _ = run_json(&partial, &["--json", "build", "."]);

    // 1. Cypher on partial store: JSON has walk_incomplete, index_state=degraded, and edge confidence;
    //    text mode prints confidence and warning.
    let cypher_json = run_json(
        &partial,
        &["--json", "cypher", "MATCH (a)-[r:calls]->(b) RETURN a, b"],
    );
    assert_eq!(cypher_json["index_state"], "degraded", "{cypher_json}");
    assert!(
        cypher_json["walk_incomplete"].is_string(),
        "cypher JSON must include walk_incomplete on partial store: {cypher_json}"
    );
    assert!(
        cypher_json["rows"][0]["confidence"].is_string(),
        "cypher row must include confidence: {cypher_json}"
    );
    assert!(
        cypher_json["rows"][0]["resolution_kind"].is_string(),
        "cypher row must include resolution_kind: {cypher_json}"
    );
    assert!(
        cypher_json["rows"][0]["resolution_source"].is_string(),
        "cypher row must include resolution_source: {cypher_json}"
    );

    let cypher_text = run_text(
        &partial,
        &["cypher", "MATCH (a)-[r:calls]->(b) RETURN a, b"],
    );
    let expected_conf = cypher_json["rows"][0]["confidence"].as_str().unwrap();
    assert!(
        cypher_text.contains(&format!("[{expected_conf}]")),
        "cypher text mode must print edge confidence:\n{cypher_text}"
    );
    assert!(
        cypher_text.contains("warning: "),
        "cypher text mode must print walk_incomplete warning on partial store:\n{cypher_text}"
    );

    // 2. Routes on partial store: JSON has walk_incomplete + degraded; text prints warning.
    let routes_json = run_json(&partial, &["--json", "routes", "."]);
    assert_eq!(routes_json["index_state"], "degraded", "{routes_json}");
    assert!(
        routes_json["walk_incomplete"].is_string(),
        "routes JSON must include walk_incomplete: {routes_json}"
    );
    let routes_text = run_text(&partial, &["routes", "."]);
    assert!(
        routes_text.contains("warning: "),
        "routes text mode must print walk_incomplete warning on partial store:\n{routes_text}"
    );

    // 3. API impact on partial store: zero-consumer route downgraded to risk=unknown, text prints warning.
    let impact_json = run_json(&partial, &["--json", "api-impact", "/api/items", "."]);
    assert_eq!(impact_json["index_state"], "degraded", "{impact_json}");
    assert!(
        impact_json["walk_incomplete"].is_string(),
        "api-impact JSON must include walk_incomplete: {impact_json}"
    );
    assert_eq!(
        impact_json["risk"], "unknown",
        "api-impact must downgrade zero-consumer risk to unknown on partial store: {impact_json}"
    );
    let impact_text = run_text(&partial, &["api-impact", "/api/items", "."]);
    assert!(
        impact_text.contains("risk: unknown"),
        "api-impact text mode must show unknown risk:\n{impact_text}"
    );
    assert!(
        impact_text.contains("warning: "),
        "api-impact text mode must print walk_incomplete warning on partial store:\n{impact_text}"
    );

    // 4. Clean store: no warnings in text mode; cypher still prints confidence.
    let clean = scratch("cypher-routes-clean");
    std::fs::write(
        clean.join("server.js"),
        "import express from 'express';\n\
         const app = express();\n\
         function helper() { return { ok: true }; }\n\
         function listItems(req, res) { return res.json(helper()); }\n\
         app.get('/api/items', listItems);\n",
    )
    .unwrap();
    let _ = run_json(&clean, &["--json", "build", "."]);

    let clean_cypher = run_text(&clean, &["cypher", "MATCH (a)-[r:calls]->(b) RETURN a, b"]);
    assert!(
        clean_cypher.contains("[extracted]")
            || clean_cypher.contains("[inferred]")
            || clean_cypher.contains("[ambiguous]"),
        "clean cypher text must still display edge confidence:\n{clean_cypher}"
    );
    assert!(
        !clean_cypher.contains("warning:"),
        "clean cypher must stay quiet:\n{clean_cypher}"
    );
    let clean_routes = run_text(&clean, &["routes", "."]);
    assert!(
        !clean_routes.contains("warning:"),
        "clean routes must stay quiet:\n{clean_routes}"
    );
    let clean_impact = run_text(&clean, &["api-impact", "/api/items", "."]);
    assert!(
        !clean_impact.contains("warning:"),
        "clean api-impact must stay quiet:\n{clean_impact}"
    );

    let _ = std::fs::remove_dir_all(&partial);
    let _ = std::fs::remove_dir_all(&clean);
}
