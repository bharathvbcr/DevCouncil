//! `devmap repo-map`: a ranked, hard-budgeted, deterministic whole-repository
//! symbol map that says what it did not show.
//!
//! The JSON keys asserted here are the ones Manvi's `devcouncil_code_extended`
//! `repo_map` kind reads through `devmap repo-map --root R --json --budget N`.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn devmap(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--root")
        .arg(root)
        .args(args)
        .output()
        .expect("devmap command")
}

fn ok_json(root: &Path, args: &[&str]) -> serde_json::Value {
    let out = devmap(root, args);
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("repo-map --json prints one JSON object")
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("devmap-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    root
}

/// `hub` is called from three files; `leaf` from none; one test file calls it too.
fn fixture(name: &str) -> PathBuf {
    let root = scratch(name);
    let write = |rel: &str, text: &str| std::fs::write(root.join(rel), text).unwrap();
    write(
        "src/core.rs",
        "pub fn hub(x: i32) -> i32 {\n    x + 1\n}\n\npub fn leaf(x: i32) -> i32 {\n    x\n}\n",
    );
    write(
        "src/a.rs",
        "use crate::core::hub;\npub fn caller_a(x: i32) -> i32 {\n    hub(x)\n}\n",
    );
    write(
        "src/b.rs",
        "use crate::core::hub;\npub fn caller_b(x: i32) -> i32 {\n    hub(x)\n}\n",
    );
    write(
        "src/c.rs",
        "use crate::core::hub;\npub fn caller_c(x: i32) -> i32 {\n    hub(x)\n}\n",
    );
    write(
        "tests/it.rs",
        "use demo::core::hub;\n#[test]\nfn hub_works() {\n    assert_eq!(hub(1), 2);\n}\n",
    );
    let built = devmap(&root, &["build"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    root
}

fn names(report: &serde_json::Value) -> Vec<String> {
    report["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|i| {
            i["qualified_name"]
                .as_str()
                .expect("qualified_name")
                .to_string()
        })
        .collect()
}

#[test]
fn the_json_shape_manvi_reads_is_published() {
    let root = fixture("repo-map-shape");
    let report = ok_json(&root, &["--json", "repo-map", "--budget", "2000"]);
    for key in [
        "index_state",
        "focus_paths",
        "budget",
        "estimated_tokens",
        "items",
        "shown",
        "hidden",
        "total",
        "truncated",
        "source_freshness",
        "resolution",
    ] {
        assert!(report.get(key).is_some(), "missing {key}: {report}");
    }
    assert_eq!(report["index_state"], "ready");
    assert_eq!(report["budget"], 2000);
    assert_eq!(report["truncated"], false);
    assert_eq!(report["hidden"], 0);
    let item = &report["items"][0];
    for key in [
        "file_path",
        "qualified_name",
        "kind",
        "start_line",
        "end_line",
        "start_byte",
        "end_byte",
        "rank",
    ] {
        assert!(item.get(key).is_some(), "item missing {key}: {item}");
    }
    assert!(
        item.get("signature").is_some() || item.get("signature_note").is_some(),
        "an item names its signature or why there is none: {item}"
    );
    assert_eq!(item["file_path"], "src/core.rs");
    assert!(
        item["qualified_name"].as_str().unwrap().ends_with("::hub"),
        "{item}"
    );
    assert_eq!(item["start_line"], 1);
    assert_eq!(report["shown"], report["items"].as_array().unwrap().len());
    assert_eq!(
        report["total"].as_u64().unwrap(),
        report["shown"].as_u64().unwrap() + report["hidden"].as_u64().unwrap()
    );
}

#[test]
fn the_most_called_symbol_ranks_first_and_tests_are_left_out() {
    let root = fixture("repo-map-rank");
    let report = ok_json(&root, &["--json", "repo-map"]);
    let names = names(&report);
    assert!(names[0].ends_with("::hub"), "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with("tests/")), "{names:?}");
    let with_tests = ok_json(&root, &["--json", "repo-map", "--include-tests"]);
    assert!(
        names.len() < self::names(&with_tests).len(),
        "--include-tests adds the test file's symbols"
    );
}

#[test]
fn two_runs_return_the_same_map() {
    let root = fixture("repo-map-determinism");
    // `source_freshness` is the lazy whole-tree freshness verdict: it depends
    // on whether the walk finished inside its wall-clock allowance, so it is
    // the one field two runs may legitimately differ in. The map is not.
    let mut first = ok_json(&root, &["--json", "repo-map"]);
    let mut second = ok_json(&root, &["--json", "repo-map"]);
    first.as_object_mut().unwrap().remove("source_freshness");
    second.as_object_mut().unwrap().remove("source_freshness");
    assert_eq!(first, second);
    assert_eq!(
        serde_json::to_string(&first["items"]).unwrap(),
        serde_json::to_string(&second["items"]).unwrap(),
        "item order and rank bits are identical"
    );
}

#[test]
fn the_budget_is_hard_and_truncation_is_named() {
    let root = fixture("repo-map-budget");
    let full = ok_json(&root, &["--json", "repo-map"]);
    let first_row_cost = {
        let tight = ok_json(&root, &["--json", "repo-map", "--budget", "1"]);
        assert_eq!(
            tight["shown"], 0,
            "no row fits one token: nothing is emitted over budget"
        );
        assert_eq!(tight["truncated"], true);
        assert_eq!(tight["hidden"], full["total"]);
        tight["budget"].as_u64().unwrap()
    };
    assert_eq!(first_row_cost, 1);
    let mut seen_partial = false;
    for budget in (10..=full["estimated_tokens"].as_u64().unwrap()).step_by(3) {
        let report = ok_json(
            &root,
            &["--json", "repo-map", "--budget", &budget.to_string()],
        );
        assert!(
            report["estimated_tokens"].as_u64().unwrap() <= budget,
            "budget {budget} exceeded: {report}"
        );
        let hidden = report["hidden"].as_u64().unwrap();
        assert_eq!(report["truncated"], hidden > 0, "{report}");
        seen_partial |= hidden > 0 && report["shown"].as_u64().unwrap() > 0;
        // A tighter map is a prefix of the fuller one.
        let got = names(&report);
        assert_eq!(got, names(&full)[..got.len()], "budget {budget}");
    }
    assert!(seen_partial, "the sweep never produced a partial map");
}

#[test]
fn a_focus_path_boosts_its_file_and_an_unknown_one_is_refused() {
    let root = fixture("repo-map-focus");
    let focused = ok_json(&root, &["--json", "repo-map", "--focus-path", "src/b.rs"]);
    assert_eq!(focused["focus_paths"][0], "src/b.rs");
    assert!(
        names(&focused)[0].ends_with("::caller_b"),
        "{:?}",
        names(&focused)
    );

    for args in [
        ["--json", "repo-map", "--focus-path", "nope/"].as_slice(),
        ["--json", "repo-map", "--language", "cobol"].as_slice(),
        ["--json", "repo-map", "--min-confidence", "2"].as_slice(),
    ] {
        let out = devmap(&root, args);
        assert!(
            !out.status.success(),
            "{args:?} must be refused, not answered empty"
        );
    }
}

#[test]
fn an_unbuilt_index_is_an_error_not_an_empty_map() {
    let root = scratch("repo-map-unbuilt");
    let out = devmap(&root, &["--json", "repo-map"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("devmap build")
            || String::from_utf8_lossy(&out.stdout).contains("devmap build"),
        "the refusal names the recovery command"
    );
}

#[test]
fn the_text_form_reports_shown_of_total_and_the_budget() {
    let root = fixture("repo-map-text");
    let out = devmap(&root, &["repo-map", "--budget", "40"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("repo-map: "), "{text}");
    assert!(text.contains("/40 tokens)"), "{text}");
    assert!(
        text.contains("hidden"),
        "a truncated text map says so: {text}"
    );
}
