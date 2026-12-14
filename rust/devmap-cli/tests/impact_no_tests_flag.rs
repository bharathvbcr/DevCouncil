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
fn no_tests_is_refused_with_json_rather_than_silently_changing_the_counts() {
    let root = corpus("json");
    let out = run(&root, &["impact", "target", "--no-tests", "--json"]);
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--no-tests filters the text answer"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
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

#[test]
fn dead_test_only_and_include_test_only_flags_filter_cfg_test_reachability() {
    let root = std::env::temp_dir().join(format!(
        "devmap-dead-test-only-{}-{}",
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
    shared_util()
}

fn shared_util() -> i32 {
    1
}

fn truly_uncalled() -> i32 {
    2
}

fn only_for_tests() -> i32 {
    3
}

fn cycle_a() -> i32 {
    cycle_b()
}

fn cycle_b() -> i32 {
    cycle_a()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_helper() -> i32 {
        only_for_tests() + shared_util() + cycle_a()
    }

    #[test]
    fn exercises_helpers() {
        assert_eq!(test_helper(), 4);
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

    // 1. Default `devmap dead` preserves backward-compatible uncalled-only output.
    let default_out = run(&root, &["dead"]);
    let default_text = String::from_utf8_lossy(&default_out.stdout).to_string();
    assert!(
        default_out.status.success(),
        "{default_text}{}",
        String::from_utf8_lossy(&default_out.stderr)
    );
    assert!(default_text.contains("truly_uncalled"), "{default_text}");
    assert!(!default_text.contains("only_for_tests"), "{default_text}");
    assert!(!default_text.contains("cycle_a"), "{default_text}");
    assert!(!default_text.contains("shared_util"), "{default_text}");

    // 2. `devmap dead --test-only` reports test-only-called symbols and cycles.
    let test_only_out = run(&root, &["dead", "--test-only"]);
    let test_only_text = String::from_utf8_lossy(&test_only_out.stdout).to_string();
    assert!(
        test_only_out.status.success(),
        "{test_only_text}{}",
        String::from_utf8_lossy(&test_only_out.stderr)
    );
    assert!(
        test_only_text.contains("only_for_tests") && test_only_text.contains("[test-only]"),
        "{test_only_text}"
    );
    assert!(
        !test_only_text.contains("truly_uncalled"),
        "{test_only_text}"
    );
    assert!(
        test_only_text.contains("cycle_a") && test_only_text.contains("test-only caller(s)"),
        "{test_only_text}"
    );

    // 3. `devmap dead --include-test-only --json` includes both scopes and keeps shared_util live.
    let all_out = run(&root, &["dead", "--include-test-only", "--json"]);
    let all_text = String::from_utf8_lossy(&all_out.stdout).to_string();
    assert!(
        all_out.status.success(),
        "{all_text}{}",
        String::from_utf8_lossy(&all_out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_str(&all_text).expect("valid JSON");
    let items = parsed["data"]["items"]
        .as_array()
        .or_else(|| parsed["items"].as_array())
        .expect("items array");
    let names: Vec<&str> = items
        .iter()
        .filter_map(|v| v["symbol_name"].as_str())
        .collect();
    assert!(names.contains(&"truly_uncalled"), "{names:?}");
    assert!(names.contains(&"only_for_tests"), "{names:?}");
    assert!(!names.contains(&"shared_util"), "{names:?}");

    // 4. Mutually exclusive flags are rejected.
    let conflict = run(&root, &["dead", "--include-test-only", "--test-only"]);
    assert!(
        !conflict.status.success(),
        "conflicting flags must be rejected"
    );

    let _ = std::fs::remove_dir_all(&root);
}
