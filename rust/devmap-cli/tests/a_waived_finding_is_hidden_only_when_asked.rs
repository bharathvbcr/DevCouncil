//! `devmap dead`, `clones`, `bloat` and `diagnostics` hide a waived finding
//! only when the command line asks.
//!
//! A repository waives a finding with a comment above the declaration or a
//! rule in `.devmap/suppressions.toml`. Both are written by whoever is
//! changing the repository, and the Go gates block on these commands'
//! default output, so the default has to stay what it was: every finding,
//! and no trace of suppression in the JSON. `--apply-suppressions` (or any
//! of the three flags that imply it) is the only way in.
//!
//! The second half is the cache. A directive is an extraction fact, stored
//! in the per-file payload; a second build that serves every file from the
//! extraction cache has to carry it, and an edit that removes the comment
//! has to remove the waiver.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run(root: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .expect("devmap");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn ok(root: &Path, args: &[&str]) -> String {
    let (success, stdout, stderr) = run(root, args);
    assert!(success, "devmap {args:?} failed: {stderr}");
    stdout
}

fn json(root: &Path, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let stdout = ok(root, &full);
    serde_json::from_str(&stdout)
        .unwrap_or_else(|error| panic!("devmap {full:?}: not JSON ({error}): {stdout}"))
}

fn scratch(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("devmap-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn dead_names(payload: &Value) -> Vec<String> {
    let mut names: Vec<String> = payload["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {payload}"))
        .iter()
        .map(|row| row["symbol_name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names
}

fn mentions_suppression(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key("suppressions") || map.values().any(mentions_suppression)
        }
        Value::Array(items) => items.iter().any(mentions_suppression),
        _ => false,
    }
}

fn clone_body(name: &str) -> String {
    format!(
        "def {name}(alpha, beta, gamma, delta):\n    step1 = alpha + beta + 7\n    step2 = step1 * gamma - delta\n    step3 = step2 + alpha * 2\n    if step3 > 10:\n        return step3 - beta\n    return step3 + gamma\n"
    )
}

const WAIVER: &str = "# devmap: allow(dead, reason=\"called by the host\")\n";

fn hooks_source(with_waiver: bool) -> String {
    let mut big = String::from("def big_dispatch(x):\n    total = 0\n");
    for i in 0..45 {
        big.push_str(&format!("    if x > {i}:\n        total += x * {i} + 1\n"));
    }
    big.push_str("    return total\n");
    format!(
        "{}def on_load():\n    return 2\n\n\ndef not_waived():\n    return 3\n\n\n# devmap: allow(clone, reason=\"kept in step by hand\")\n{}\n\n# devmap: allow(bloat, reason=\"dispatch table\")\n{big}",
        if with_waiver { WAIVER } else { "" },
        clone_body("left_copy"),
    )
}

fn write_repo(root: &Path) {
    std::fs::write(
        root.join("app.py"),
        "def main_entry():\n    return 1\n\n\nif __name__ == \"__main__\":\n    main_entry()\n",
    )
    .unwrap();
    std::fs::write(root.join("hooks.py"), hooks_source(true)).unwrap();
    std::fs::write(
        root.join("other.py"),
        format!("{}\n", clone_body("right_copy")),
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".devmap")).unwrap();
    std::fs::write(
        root.join(".devmap/suppressions.toml"),
        "[[suppressions]]\nkind = \"dead\"\npath = \"other.py\"\nreason = \"scheduled for removal\"\n",
    )
    .unwrap();
}

const ALL_DEAD: [&str; 5] = [
    "big_dispatch",
    "left_copy",
    "not_waived",
    "on_load",
    "right_copy",
];

#[test]
fn the_default_output_is_every_finding_and_the_flags_are_the_only_way_in() {
    let root = scratch("waived-default");
    write_repo(&root);
    ok(&root, &["build", "."]);

    // What a gate runs: `dead --budget N`, `clones --budget N`,
    // `diagnostics --budget N [--no-churn]`.
    let dead = json(&root, &["dead", "--budget", "4000"]);
    assert_eq!(dead_names(&dead), ALL_DEAD);
    assert!(!mentions_suppression(&dead), "{dead}");
    let clones = json(&root, &["clones", "--budget", "4000"]);
    assert_eq!(clones["groups"]["total"], 1, "{clones}");
    assert!(!mentions_suppression(&clones), "{clones}");
    let bloat = json(&root, &["bloat", "--budget", "4000"]);
    assert_eq!(bloat["oversized_symbols"]["total"], 1, "{bloat}");
    assert!(!mentions_suppression(&bloat), "{bloat}");
    let diagnostics = json(&root, &["diagnostics", "--budget", "8000", "--no-churn"]);
    assert_eq!(diagnostics["dead"]["total"], dead["total"], "{diagnostics}");
    assert_eq!(diagnostics["clones"]["groups"]["total"], 1);
    assert!(!mentions_suppression(&diagnostics), "{diagnostics}");
    let text = ok(&root, &["dead", "--budget", "4000"]);
    assert!(text.contains("on_load"), "{text}");
    assert!(!text.contains("suppress"), "{text}");

    // Asked, each hides what was waived and says how much.
    let dead = json(&root, &["dead", "--budget", "4000", "--apply-suppressions"]);
    assert_eq!(
        dead_names(&dead),
        ["big_dispatch", "left_copy", "not_waived"]
    );
    assert_eq!(dead["total"], 3);
    assert_eq!(dead["suppressions"]["suppressed_by_kind"]["dead"], 2);
    assert!(dead["suppressions"].get("suppressed_items").is_none());
    let clones = json(
        &root,
        &["clones", "--budget", "4000", "--apply-suppressions"],
    );
    assert_eq!(clones["groups"]["total"], 0, "{clones}");
    assert_eq!(clones["suppressions"]["suppressed_count"], 1);
    let bloat = json(
        &root,
        &["bloat", "--budget", "4000", "--apply-suppressions"],
    );
    assert_eq!(bloat["oversized_symbols"]["total"], 0, "{bloat}");
    assert_eq!(bloat["suppressions"]["suppressed_count"], 1);
    let diagnostics = json(
        &root,
        &[
            "diagnostics",
            "--budget",
            "8000",
            "--no-churn",
            "--apply-suppressions",
        ],
    );
    assert_eq!(diagnostics["dead"]["total"], 3, "{diagnostics}");
    assert_eq!(diagnostics["clones"]["groups"]["total"], 0);
    assert_eq!(diagnostics["clones"]["suppressions"]["suppressed_count"], 1);

    // The text form says it too, with the reason when asked to list.
    let text = ok(&root, &["dead", "--budget", "4000", "--include-suppressed"]);
    assert!(
        text.contains("suppressed: 2 finding(s) hidden by inline directives and .devmap/suppressions.toml (dead 2)"),
        "{text}"
    );
    assert!(
        text.contains("hooks.py::on_load: called by the host"),
        "{text}"
    );
    assert!(text.contains("scheduled for removal"), "{text}");

    // `--suppressions` replaces the discovered allowlist; a file that is not
    // there, or not in the repository, is an error and not an empty list.
    std::fs::write(
        root.join("mine.toml"),
        "[[suppressions]]\nkind = \"dead\"\npath = \"hooks.py\"\nsymbol = \"not_waived\"\nreason = \"mine\"\n\n[[suppressions]]\nkind = \"dead\"\npath = \"gone.py\"\nreason = \"matches nothing\"\n",
    )
    .unwrap();
    let dead = json(
        &root,
        &[
            "dead",
            "--budget",
            "4000",
            "--suppressions",
            "mine.toml",
            "--audit-suppressions",
        ],
    );
    assert_eq!(
        dead_names(&dead),
        ["big_dispatch", "left_copy", "right_copy"]
    );
    let stale = dead["suppressions"]["stale_suppressions"]
        .as_array()
        .expect("audited");
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert_eq!(stale[0]["stale_reason"], "unmatched");
    for missing in ["nowhere.toml", "../outside.toml"] {
        let (success, stdout, stderr) = run(
            &root,
            &["dead", "--budget", "4000", "--suppressions", missing],
        );
        assert!(!success, "{missing}: {stdout}");
        assert!(stderr.contains("suppressions"), "{missing}: {stderr}");
        assert!(!stdout.contains("on_load"), "{missing}: {stdout}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_directive_survives_the_extraction_cache_and_leaves_with_its_comment() {
    let root = scratch("waived-warm");
    write_repo(&root);
    let asked = ["dead", "--budget", "4000", "--apply-suppressions"];
    let waived = ["big_dispatch", "left_copy", "not_waived"];

    ok(&root, &["build", "."]);
    assert_eq!(dead_names(&json(&root, &asked)), waived, "cold build");

    // Nothing changed: every file is served from the extraction cache.
    ok(&root, &["build", "."]);
    assert_eq!(dead_names(&json(&root, &asked)), waived, "warm build");

    // A different file changes; hooks.py's payload is reused as it stands.
    std::fs::write(
        root.join("app.py"),
        "def main_entry():\n    return 11\n\n\nif __name__ == \"__main__\":\n    main_entry()\n",
    )
    .unwrap();
    ok(&root, &["build", "."]);
    assert_eq!(
        dead_names(&json(&root, &asked)),
        waived,
        "the directive must survive a build that did not re-extract its file"
    );
    assert_eq!(
        dead_names(&json(&root, &["dead", "--budget", "4000"])),
        ALL_DEAD,
        "and never reach the default output"
    );

    // The comment goes; so does the waiver, in the build that sees the edit.
    std::fs::write(root.join("hooks.py"), hooks_source(false)).unwrap();
    ok(&root, &["build", "."]);
    let after = json(&root, &asked);
    assert_eq!(
        dead_names(&after),
        ["big_dispatch", "left_copy", "not_waived", "on_load"]
    );
    assert_eq!(after["suppressions"]["suppressed_by_kind"]["dead"], 1);
    let _ = std::fs::remove_dir_all(&root);
}
