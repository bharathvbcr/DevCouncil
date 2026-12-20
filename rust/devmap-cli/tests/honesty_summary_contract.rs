//! Integration tests for the structured `HonestySummary` contract across
//! `search`, `search --semantic`, `ask`, and traversal (`impact`) commands.

use std::path::{Path, PathBuf};
use std::process::Command;

fn devmap() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn run(root: &Path, args: &[std::ffi::OsString]) -> (String, String, bool) {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        // These tests are about how caveats are graded, not about the lazy
        // freshness walk. Its 30 ms CLI default is wall-clock and cancels when
        // the host does not schedule the walk in time, which adds a
        // "freshness unverified" `warning:` to an otherwise clean answer.
        // The walk ends as soon as it has compared the tree; this ceiling only
        // bounds a walk that never finishes. `cli_lazy_freshness_walk` covers
        // the 30 ms default and its cancellation.
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.success(),
    )
}

fn json(root: &Path, args: &[std::ffi::OsString]) -> serde_json::Value {
    let (stdout, stderr, ok) = run(root, args);
    serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "devmap {args:?} stdout is not JSON (ok={ok}, {error}): {stdout}\n--- stderr ---\n{stderr}"
        )
    })
}

fn arg(text: &str) -> std::ffi::OsString {
    std::ffi::OsString::from(text)
}

fn temp_repo(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-honesty-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

#[test]
fn search_semantic_and_ask_render_honesty_and_retain_walk_incomplete() {
    let root = temp_repo("search-ask");
    std::fs::write(
        root.join("app.py"),
        "def target_fn():\n    return 1\n\ndef caller_fn():\n    return target_fn()\n",
    )
    .unwrap();
    // Unlinked grammar produces a real parse failure referencing `target_fn`.
    std::fs::write(root.join("extra.vb"), "target_fn()\n").unwrap();

    let db = root.join("index.sqlite");
    let (_, stderr, ok) = run(
        &root,
        &[
            arg("--db"),
            db.clone().into_os_string(),
            arg("build"),
            root.clone().into_os_string(),
        ],
    );
    assert!(ok, "build failed: {stderr}");

    // 1. `devmap search --semantic` and `devmap search` on an unmatched multi-word
    // query render warning caveats in text mode and carry both `honesty` and legacy
    // `walk_incomplete` in JSON mode.
    for search_args in [
        vec![arg("search"), arg("--semantic"), arg("missing symbol xyz")],
        vec![arg("search"), arg("missing symbol xyz")],
    ] {
        let mut text_args = vec![arg("--db"), db.clone().into_os_string()];
        text_args.extend(search_args.iter().cloned());
        let (stdout, stderr, ok) = run(&root, &text_args);
        assert!(ok, "search failed: {stderr}");
        let combined = format!("{stdout}\n{stderr}");
        assert!(
            combined.contains("warning:"),
            "expected search human output to render honesty warning for {search_args:?}, got:\n{combined}"
        );

        let mut json_args = vec![arg("--json"), arg("--db"), db.clone().into_os_string()];
        json_args.extend(search_args.iter().cloned());
        let search_json = json(&root, &json_args);
        assert!(
            search_json["walk_incomplete"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "expected legacy walk_incomplete on search JSON: {search_json}"
        );
        let caveats = search_json["honesty"]["caveats"]
            .as_array()
            .expect("expected honesty.caveats array on search JSON");
        assert!(
            !caveats.is_empty(),
            "expected non-empty honesty.caveats on search JSON: {search_json}"
        );
    }

    // 2. `devmap ask` renders honesty warnings in human output and keeps
    // both `honesty` and `walk_incomplete` in JSON mode when a scope/coverage
    // caveat applies to the answer.
    let (stdout, stderr, ok) = run(
        &root,
        &[
            arg("--db"),
            db.clone().into_os_string(),
            arg("ask"),
            arg("missing symbol xyz"),
        ],
    );
    assert!(ok, "ask failed: {stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("warning:"),
        "expected ask human output to render honesty warning, got:\n{combined}"
    );

    let ask_json = json(
        &root,
        &[
            arg("--json"),
            arg("--db"),
            db.clone().into_os_string(),
            arg("ask"),
            arg("missing symbol xyz"),
        ],
    );
    assert!(
        ask_json["walk_incomplete"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "expected legacy walk_incomplete on ask JSON: {ask_json}"
    );
    let ask_caveats = ask_json["honesty"]["caveats"]
        .as_array()
        .expect("expected honesty.caveats array on ask JSON");
    assert!(
        !ask_caveats.is_empty(),
        "expected non-empty honesty.caveats on ask JSON: {ask_json}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn depth_stop_alone_is_note_but_depth_plus_coverage_warning_stays_warning() {
    // Clean repo: depth-only stop renders as `note:`.
    let clean = temp_repo("depth-only");
    std::fs::write(
        clean.join("chain.py"),
        "def leaf():\n    return 1\n\ndef mid():\n    return leaf()\n\ndef top():\n    return mid()\n",
    )
    .unwrap();
    let clean_db = clean.join("index.sqlite");
    let (_, stderr, ok) = run(
        &clean,
        &[
            arg("--db"),
            clean_db.clone().into_os_string(),
            arg("build"),
            clean.clone().into_os_string(),
        ],
    );
    assert!(ok, "clean build failed: {stderr}");

    let (stdout, stderr, ok) = run(
        &clean,
        &[
            arg("--db"),
            clean_db.clone().into_os_string(),
            arg("impact"),
            arg("leaf"),
            arg("--depth"),
            arg("1"),
        ],
    );
    assert!(ok, "clean impact failed: {stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("note: stopped at the requested depth 1"),
        "expected depth-only stop to render as `note:`, got:\n{combined}"
    );
    assert!(
        !combined.contains("warning:"),
        "depth-only stop must not emit `warning:`, got:\n{combined}"
    );

    // Repo with both a depth stop AND a failed parse: must NOT downgrade the
    // warning caveat to `note:`.
    let mixed = temp_repo("depth-and-warning");
    std::fs::write(
        mixed.join("chain.py"),
        "def leaf():\n    return 1\n\ndef mid():\n    return leaf()\n\ndef top():\n    return mid()\n",
    )
    .unwrap();
    std::fs::write(mixed.join("unparsed.vb"), "leaf()\n").unwrap();
    let mixed_db = mixed.join("index.sqlite");
    let (_, stderr, ok) = run(
        &mixed,
        &[
            arg("--db"),
            mixed_db.clone().into_os_string(),
            arg("build"),
            mixed.clone().into_os_string(),
        ],
    );
    assert!(ok, "mixed build failed: {stderr}");

    let (stdout, stderr, ok) = run(
        &mixed,
        &[
            arg("--db"),
            mixed_db.clone().into_os_string(),
            arg("impact"),
            arg("leaf"),
            arg("--depth"),
            arg("1"),
        ],
    );
    assert!(ok, "mixed impact failed: {stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("warning: stopped at the requested depth 1"),
        "expected mixed depth + coverage gap to render depth stop under warning, got:\n{combined}"
    );
    assert!(
        combined.contains("warning: 1 file(s) failed to parse"),
        "expected parse failure warning alongside depth stop, got:\n{combined}"
    );
    assert!(
        !combined.contains("note:"),
        "multi-caveat response must not downgrade to `note:`, got:\n{combined}"
    );

    let mixed_json = json(
        &mixed,
        &[
            arg("--json"),
            arg("--db"),
            mixed_db.clone().into_os_string(),
            arg("impact"),
            arg("leaf"),
            arg("--depth"),
            arg("1"),
        ],
    );
    assert!(
        mixed_json["walk_incomplete"]
            .as_str()
            .is_some_and(|s| s.contains("stopped at depth 1")),
        "expected walk_incomplete to retain depth stop in JSON: {mixed_json}"
    );
    let caveats = mixed_json["honesty"]["caveats"]
        .as_array()
        .expect("expected honesty.caveats array on mixed impact JSON");
    assert!(
        caveats.len() >= 2,
        "expected at least 2 structured caveats (depth + warning), got: {mixed_json}"
    );

    let _ = std::fs::remove_dir_all(&clean);
    let _ = std::fs::remove_dir_all(&mixed);
}

#[test]
fn federate_impact_cli_emits_typed_honesty_complete_and_all_repos_examined() {
    let base = temp_repo("federate-impact");
    let app = base.join("app");
    let lib = base.join("lib");
    std::fs::create_dir_all(lib.join("pkg")).unwrap();
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        lib.join("pkg/__init__.py"),
        "def shared_helper(rows):\n    return sum(rows)\n",
    )
    .unwrap();
    std::fs::write(
        app.join("main.py"),
        "from pkg import shared_helper\n\ndef run(rows):\n    return shared_helper(rows)\n",
    )
    .unwrap();

    for repo in [&lib, &app] {
        let (_, stderr, ok) = run(repo, &[arg("build"), repo.clone().into_os_string()]);
        assert!(ok, "build failed for {}: {stderr}", repo.display());
    }

    let manifest = base.join("workspace.json");
    std::fs::write(
        &manifest,
        serde_json::json!({
            "version": 1,
            "repos": [
                {"name": "app", "root": app.display().to_string()},
                {"name": "lib", "root": lib.display().to_string()}
            ]
        })
        .to_string(),
    )
    .unwrap();

    // 1. Clean federated impact walk.
    let clean_json = json(
        &base,
        &[
            arg("--json"),
            arg("federate"),
            arg("impact"),
            arg("shared_helper"),
            arg("--workspace"),
            manifest.clone().into_os_string(),
        ],
    );
    assert_eq!(
        clean_json["complete"],
        serde_json::json!(true),
        "{clean_json}"
    );
    assert_eq!(
        clean_json["all_repos_examined"],
        serde_json::json!(true),
        "{clean_json}"
    );
    assert_eq!(
        clean_json["walk_incomplete"],
        serde_json::json!(false),
        "{clean_json}"
    );
    assert!(clean_json.get("honesty").is_none(), "{clean_json}");

    // 2. Truncated walk (`--limit 1`): complete=false, all_repos_examined=true, honesty has node_limit.
    let trunc_json = json(
        &base,
        &[
            arg("--json"),
            arg("federate"),
            arg("impact"),
            arg("shared_helper"),
            arg("--workspace"),
            manifest.clone().into_os_string(),
            arg("--limit"),
            arg("1"),
        ],
    );
    assert_eq!(
        trunc_json["truncated"],
        serde_json::json!(true),
        "{trunc_json}"
    );
    assert_eq!(
        trunc_json["all_repos_examined"],
        serde_json::json!(true),
        "{trunc_json}"
    );
    assert_eq!(
        trunc_json["complete"],
        serde_json::json!(false),
        "{trunc_json}"
    );
    assert_eq!(
        trunc_json["walk_incomplete"],
        serde_json::json!(true),
        "{trunc_json}"
    );
    let caveats = trunc_json["honesty"]["caveats"]
        .as_array()
        .expect("expected honesty.caveats on truncated federate impact");
    assert!(
        caveats.iter().any(|c| c["category"] == "node_limit"),
        "expected node_limit caveat: {trunc_json}"
    );
    assert_eq!(
        caveats.len(),
        trunc_json["walk_incomplete_reasons"]
            .as_array()
            .expect("reasons")
            .len()
    );

    let (stdout, stderr, ok) = run(
        &base,
        &[
            arg("federate"),
            arg("impact"),
            arg("shared_helper"),
            arg("--workspace"),
            manifest.clone().into_os_string(),
            arg("--limit"),
            arg("1"),
        ],
    );
    assert!(ok, "text federate impact failed: {stderr}");
    let combined = format!("{stdout}\n{stderr}");
    assert!(
        combined.contains("complete=false all_repos_examined=true"),
        "expected complete/all_repos_examined in text header: {combined}"
    );
    assert!(
        combined.contains("warning:"),
        "expected warning line from honesty summary in text output: {combined}"
    );

    // 3. Stale sibling store with `--check-freshness`: complete=false, all_repos_examined=true, stale_store caveat.
    std::fs::write(
        lib.join("pkg/__init__.py"),
        "def shared_helper(rows):\n    return sum(rows) + 1\n",
    )
    .unwrap();
    let stale_json = json(
        &base,
        &[
            arg("--json"),
            arg("federate"),
            arg("impact"),
            arg("shared_helper"),
            arg("--workspace"),
            manifest.clone().into_os_string(),
            arg("--check-freshness"),
        ],
    );
    assert_eq!(
        stale_json["all_repos_examined"],
        serde_json::json!(true),
        "{stale_json}"
    );
    assert_eq!(
        stale_json["complete"],
        serde_json::json!(false),
        "{stale_json}"
    );
    assert_eq!(
        stale_json["walk_incomplete"],
        serde_json::json!(true),
        "{stale_json}"
    );
    assert!(
        stale_json["honesty"]["caveats"]
            .as_array()
            .is_some_and(|cs| cs.iter().any(|c| c["category"] == "stale_store")),
        "expected stale_store caveat: {stale_json}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn ask_and_ask_evidence_degrade_cleanly_when_lexical_index_is_missing() {
    let root = temp_repo("ask-lexical-fallback");
    std::fs::write(
        root.join("auth.py"),
        "def verify_token(token):\n    return token == 'ok'\n",
    )
    .unwrap();

    let db = root.join("index.sqlite");
    let (_, stderr, ok) = run(
        &root,
        &[
            arg("--db"),
            db.clone().into_os_string(),
            arg("build"),
            root.clone().into_os_string(),
        ],
    );
    assert!(ok, "build failed: {stderr}");

    // Plain `devmap ask` without `lexical.bin` exits 0, returns symbol hits,
    // emits `note:` (not `warning:`) in text mode, and records the lexical.bin
    // honesty caveat in JSON mode.
    let (stdout, stderr, ok) = run(
        &root,
        &[
            arg("--db"),
            db.clone().into_os_string(),
            arg("ask"),
            arg("verify_token"),
        ],
    );
    assert!(ok, "ask failed: {stderr}");
    assert!(stdout.contains("verify_token"), "{stdout}");
    assert!(
        stdout.contains("note:") && stdout.contains("lexical.bin"),
        "expected note caveat naming lexical.bin in clean ask output:\n{stdout}"
    );
    assert!(
        !stdout.contains("warning:"),
        "missing optional lexical.bin must not emit warning on clean repo:\n{stdout}"
    );

    let ask_json = json(
        &root,
        &[
            arg("--json"),
            arg("--db"),
            db.clone().into_os_string(),
            arg("ask"),
            arg("verify_token"),
        ],
    );
    assert!(
        ask_json["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "expected non-empty ask items: {ask_json}"
    );
    assert!(
        ask_json["walk_incomplete"]
            .as_str()
            .is_some_and(|s| s.contains("lexical.bin")),
        "expected lexical.bin caveat in walk_incomplete: {ask_json}"
    );
    assert!(
        ask_json["honesty"]["caveats"].as_array().is_some_and(|cs| {
            cs.iter().any(|c| {
                c["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("lexical.bin"))
            })
        }),
        "expected lexical.bin caveat in honesty.caveats: {ask_json}"
    );

    // `devmap ask --evidence` also exits 0 with the same graceful degradation.
    let (ev_stdout, ev_stderr, ev_ok) = run(
        &root,
        &[
            arg("--db"),
            db.clone().into_os_string(),
            arg("ask"),
            arg("--evidence"),
            arg("verify_token"),
        ],
    );
    assert!(ev_ok, "ask --evidence failed: {ev_stderr}");
    assert!(ev_stdout.contains("auth.py"), "{ev_stdout}");
    assert!(
        ev_stdout.contains("note:") && ev_stdout.contains("lexical.bin"),
        "expected note caveat naming lexical.bin in ask --evidence output:\n{ev_stdout}"
    );

    let ev_json = json(
        &root,
        &[
            arg("--json"),
            arg("--db"),
            db.clone().into_os_string(),
            arg("ask"),
            arg("--evidence"),
            arg("verify_token"),
        ],
    );
    assert!(
        ev_json["files"]
            .as_array()
            .is_some_and(|files| !files.is_empty()),
        "expected non-empty evidence files: {ev_json}"
    );
    assert!(
        ev_json["walk_incomplete"]
            .as_str()
            .is_some_and(|s| s.contains("lexical.bin")),
        "expected lexical.bin caveat in evidence walk_incomplete: {ev_json}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
