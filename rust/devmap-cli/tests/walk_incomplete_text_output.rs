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
        // Text mode prints a freshness-unverified footer when the lazy walk's
        // 30 ms default cancels on a loaded host; give it room to finish.
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "2000")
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

/// Index `rel` (a real CFML component) with the CLI, then write one more
/// generation in which the same unchanged file declares `name`. See the
/// comment at the call site for why the declaration has to be added.
fn write_call_blind_declaration(root: &Path, rel: &str, name: &str) {
    use devmap_extract::model::SymbolKind;
    let source = "<cfcomponent>\n</cfcomponent>\n";
    std::fs::create_dir_all(root.join(rel).parent().unwrap()).unwrap();
    std::fs::write(root.join(rel), source).unwrap();
    let _ = run_json(root, &["--json", "build", "."]);

    let mut ext = devmap_extract::extract_file(rel, source);
    assert_eq!(ext.language, "cfml", "fixture assumption: {rel} is CFML");
    assert!(
        ext.is_call_blind(),
        "fixture assumption: a grammar read {rel} and CFML has no call extractor: {:?} {:?}",
        ext.parse_outcome,
        ext.engine
    );
    let mut symbol = ext
        .symbols
        .iter()
        .find(|symbol| symbol.kind == SymbolKind::File)
        .expect("fixture assumption: the File node is emitted")
        .clone();
    symbol.name = name.to_string();
    symbol.qualified_name = format!("{rel}::{name}");
    symbol.kind = SymbolKind::Function;
    ext.symbols.push(symbol);

    let extractions = vec![ext];
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = devmap_store::Store::open(devmap_extract::paths::store_path(root)).unwrap();
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap();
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

    // 3. Call-blind file: callers/callees are Unavailable and must print an
    // unavailable label instead of `0 of 0`.
    //
    // This was a Terraform resource until #192 gave HCL a call extractor, after
    // which `main.tf` is no longer call-blind and its empty caller list is a
    // real measurement. CFML is the one linked call-blind grammar left and it
    // declares nothing, so no file the CLI can index yields a call-blind
    // declaration. The fixture is therefore the real CLI build of a real CFML
    // file, followed by one generation written through the store with a
    // declaration added to that same, unchanged file — the move
    // `devmap-analyze`'s `call_blind_file` and devmap-query's
    // `a_call_blind_target_is_unavailable_not_empty` make for the same reason.
    // What is under test is the CLI's rendering of the store's answer.
    let blind = scratch("explore-blind");
    write_call_blind_declaration(&blind, "views/Bucket.cfc", "data_bucket");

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
