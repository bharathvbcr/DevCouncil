//! `devmap impact --no-tests`: the caller list an agent asked for, without the
//! test functions that also call the target.
//!
//! Measured in benchmarks/agenttokens (PREREG.md): asked for non-test callers,
//! agents piped `impact` through `grep -v _test`, which works for Go file names
//! and misses a Rust `#[cfg(test)]` module inside a source file. The flag must
//! catch both, and must say how many it left out so a short list is never read
//! as the whole population.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"))
}

fn corpus(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-no-tests-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("tests")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn target() -> u32 {\n    1\n}\n\n\
         pub fn production_caller() -> u32 {\n    target()\n}\n\n\
         pub fn top() -> u32 {\n    production_caller()\n}\n\n\
         #[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    \
         fn inline_test_calls_target() {\n        assert_eq!(target(), 1);\n    }\n}\n",
    )
    .unwrap();
    std::fs::write(
        root.join("tests/outside.rs"),
        "use fixture::target;\n\n#[test]\nfn file_test_calls_target() {\n    assert_eq!(target(), 1);\n}\n",
    )
    .unwrap();
    let built = run(&root, &["build", "."]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    root
}

#[test]
fn no_tests_leaves_out_file_and_inline_test_callers_and_counts_them() {
    let root = corpus("both");
    let all = run(&root, &["impact", "target", "--depth", "1"]);
    let all_text = String::from_utf8_lossy(&all.stdout).to_string();
    assert!(
        all.status.success(),
        "{all_text}{}",
        String::from_utf8_lossy(&all.stderr)
    );
    assert!(all_text.contains("production_caller"), "{all_text}");
    assert!(
        all_text.contains("inline_test_calls_target"),
        "precondition: the inline test is a caller without the flag: {all_text}"
    );

    let out = run(&root, &["impact", "target", "--depth", "1", "--no-tests"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("production_caller"),
        "the production caller stays: {text}"
    );
    assert!(
        !text.contains("inline_test_calls_target"),
        "a #[cfg(test)] function inside src/ is a test caller: {text}"
    );
    assert!(!text.contains("file_test_calls_target"), "{text}");
    let callers = |t: &str| {
        t.lines()
            .filter(|l| l.contains("  --"))
            .filter_map(|l| l.split("  --").next())
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    };
    let dropped = callers(&all_text) - callers(&text);
    assert_eq!(dropped, 2, "one inline test and one test file: {all_text}");
    assert!(dropped > 0, "{all_text}\n---\n{text}");
    assert!(
        text.contains(&format!("left out {dropped} test caller(s) (--no-tests)")),
        "the count of what was left out must be printed: {text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_tests_with_json_omits_test_callers_and_reports_filter_metadata() {
    let root = corpus("json-flat");

    let unfiltered = run(&root, &["impact", "target", "--depth", "1", "--json"]);
    assert!(
        unfiltered.status.success(),
        "unfiltered impact --json failed: {}",
        String::from_utf8_lossy(&unfiltered.stderr)
    );
    let unfiltered_json: serde_json::Value =
        serde_json::from_slice(&unfiltered.stdout).expect("unfiltered stdout is valid JSON");
    assert!(
        unfiltered_json.get("tests_excluded").is_none(),
        "unfiltered JSON must not include tests_excluded: {unfiltered_json}"
    );
    assert!(
        unfiltered_json.get("dropped_test_callers").is_none(),
        "unfiltered JSON must not include dropped_test_callers: {unfiltered_json}"
    );
    assert!(
        unfiltered_json.get("dropped_test_band_nodes").is_none(),
        "unfiltered JSON must not include dropped_test_band_nodes: {unfiltered_json}"
    );
    assert!(
        unfiltered_json.get("unclassified_hidden").is_none(),
        "unfiltered JSON must not include unclassified_hidden: {unfiltered_json}"
    );
    let unfiltered_items = unfiltered_json["items"]
        .as_array()
        .expect("unfiltered items array");
    assert!(
        unfiltered_items.iter().any(|item| {
            item["source_symbol"]
                .as_str()
                .is_some_and(|s| s.contains("inline_test_calls_target"))
        }),
        "precondition: unfiltered JSON includes inline test caller: {unfiltered_json}"
    );
    assert!(
        unfiltered_items.iter().any(|item| {
            item["source_symbol"]
                .as_str()
                .is_some_and(|s| s.contains("file_test_calls_target"))
        }),
        "precondition: unfiltered JSON includes file test caller: {unfiltered_json}"
    );

    let out = run(
        &root,
        &["impact", "target", "--depth", "1", "--no-tests", "--json"],
    );
    assert!(
        out.status.success(),
        "impact --no-tests --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("filtered stdout is valid JSON");
    let items = json["items"].as_array().expect("filtered items array");
    assert!(
        items.iter().any(|item| {
            item["source_symbol"]
                .as_str()
                .is_some_and(|s| s.contains("production_caller"))
        }),
        "production caller must remain in items: {json}"
    );
    assert!(
        !items.iter().any(|item| {
            item["source_symbol"].as_str().is_some_and(|s| {
                s.contains("inline_test_calls_target") || s.contains("file_test_calls_target")
            })
        }),
        "test callers must be omitted from items: {json}"
    );

    let shown = json["shown"].as_u64().expect("shown count");
    let hidden = json["hidden"].as_u64().expect("hidden count");
    let total = json["total"].as_u64().expect("total count");
    assert_eq!(
        shown,
        items.len() as u64,
        "shown must match items.len(): {json}"
    );
    assert_eq!(
        shown + hidden,
        total,
        "shown + hidden must equal total: {json}"
    );
    assert_eq!(
        json["truncated"].as_bool(),
        Some(hidden > 0),
        "truncated must match hidden > 0: {json}"
    );
    assert!(
        total < unfiltered_json["total"].as_u64().expect("unfiltered total"),
        "total must shrink after dropping test callers: unfiltered={unfiltered_json} filtered={json}"
    );
    assert_eq!(
        json["tests_excluded"].as_bool(),
        Some(true),
        "tests_excluded must be true: {json}"
    );
    assert_eq!(
        json["dropped_test_callers"].as_u64(),
        Some(2),
        "dropped_test_callers must report both inline and file test callers: {json}"
    );
    assert!(
        json.get("dropped_test_band_nodes").is_none(),
        "flat --no-tests --json must not include dropped_test_band_nodes: {json}"
    );
    assert!(
        json.get("unclassified_hidden").is_none(),
        "unclassified_hidden must be omitted when 0: {json}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn no_tests_with_layers_and_json_omits_test_nodes_and_reports_band_metadata() {
    let root = corpus("json-layers");
    let out = run(
        &root,
        &[
            "impact",
            "target",
            "--depth",
            "1",
            "--layers",
            "--no-tests",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "impact --layers --no-tests --json failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("layered filtered stdout is valid JSON");

    let items = json["items"].as_array().expect("items array");
    assert!(
        items.iter().any(|item| {
            item["source_symbol"]
                .as_str()
                .is_some_and(|s| s.contains("production_caller"))
        }),
        "production caller must remain in layered items: {json}"
    );
    assert!(
        !items.iter().any(|item| {
            item["source_symbol"].as_str().is_some_and(|s| {
                s.contains("inline_test_calls_target") || s.contains("file_test_calls_target")
            })
        }),
        "test callers must be omitted from layered items: {json}"
    );

    let layer_items = json["blast_radius"]["layers"]["items"]
        .as_array()
        .expect("blast_radius.layers.items array");
    let all_nodes: Vec<&str> = layer_items
        .iter()
        .flat_map(|layer| {
            layer["nodes"]
                .as_array()
                .expect("layer nodes array")
                .iter()
                .filter_map(serde_json::Value::as_str)
        })
        .collect();
    assert!(
        all_nodes.iter().any(|n| n.contains("production_caller")),
        "production_caller must remain in blast_radius layers: {json}"
    );
    assert!(
        !all_nodes.iter().any(|n| {
            n.contains("inline_test_calls_target") || n.contains("file_test_calls_target")
        }),
        "test nodes must be omitted from blast_radius layers: {json}"
    );
    assert_eq!(
        json["blast_radius"]["total_impacted"].as_u64(),
        Some(1),
        "total_impacted must reflect only production callers: {json}"
    );
    assert!(
        json["blast_radius"].get("next_cursor").is_none()
            || json["blast_radius"]["next_cursor"].is_null(),
        "next_cursor must be cleared when test nodes are dropped: {json}"
    );
    assert_eq!(
        json["tests_excluded"].as_bool(),
        Some(true),
        "tests_excluded must be true: {json}"
    );
    assert_eq!(
        json["dropped_test_callers"].as_u64(),
        Some(2),
        "dropped_test_callers must report 2: {json}"
    );
    assert_eq!(
        json["dropped_test_band_nodes"].as_u64(),
        Some(2),
        "dropped_test_band_nodes must report 2: {json}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_walk_stopped_at_the_requested_depth_says_so_rather_than_incomplete() {
    let root = corpus("depth");
    // `top` calls `production_caller`, so a depth-1 walk stops with a caller
    // left unexpanded: the depth cap is really hit.
    let out = run(&root, &["impact", "target", "--depth", "1"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        text.contains("note: stopped at the requested depth 1; raise --depth"),
        "the cap must be reported, as the caller's own depth: {text}"
    );
    assert!(
        !text.contains("the walk did not complete: stopped at depth 1"),
        "a stop at the requested depth is not an incomplete answer: {text}"
    );
    let deeper = run(&root, &["impact", "target", "--depth", "2"]);
    assert!(
        String::from_utf8_lossy(&deeper.stdout).contains("top"),
        "raising --depth finds the caller the note pointed at"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// `devmap dead` text must tell a symbol only tests reach from one nothing
/// reaches: the first is deleted together with its tests, the second alone.
#[test]
fn dead_text_tags_rows_and_clusters_only_tests_reach() {
    let root = std::env::temp_dir().join(format!(
        "devmap-dead-test-tags-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/lib.rs"),
        r#"
pub fn entry() -> i32 {
    1
}

fn truly_uncalled() -> i32 {
    2
}

fn only_for_tests() -> i32 {
    3
}

fn tested_cycle_a() -> i32 {
    tested_cycle_b()
}

fn tested_cycle_b() -> i32 {
    tested_cycle_a()
}

fn orphan_cycle_a() -> i32 {
    orphan_cycle_b()
}

fn orphan_cycle_b() -> i32 {
    orphan_cycle_a()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exercises_helpers() {
        assert_eq!(only_for_tests() + tested_cycle_a(), 4);
    }
}
"#,
    )
    .unwrap();
    let built = run(&root, &["build", "."]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    let out = run(&root, &["dead"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = |needle: &str| {
        text.lines()
            .find(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("no line naming {needle}: {text}"))
    };

    assert!(
        line("src/lib.rs::only_for_tests").contains("src/lib.rs::only_for_tests  [test-only]"),
        "{text}"
    );
    assert!(
        !line("src/lib.rs::truly_uncalled").contains("test-only"),
        "{text}"
    );
    let cluster = |member: &str| {
        text.lines()
            .find(|line| line.contains("symbols:") && line.contains(member))
            .unwrap_or_else(|| panic!("no cluster naming {member}: {text}"))
    };
    assert!(
        cluster("tested_cycle_a").ends_with("(1 test-only caller(s))"),
        "{text}"
    );
    assert!(!cluster("orphan_cycle_a").contains("test-only"), "{text}");

    let _ = std::fs::remove_dir_all(&root);
}
