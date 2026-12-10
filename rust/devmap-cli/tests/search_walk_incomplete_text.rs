//! `devmap search`, `devmap search --semantic`, and non-evidence `devmap ask`
//! must print `walk_incomplete` warnings in both default text mode and
//! `--verbose` mode whenever the query engine emits a coverage caveat.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"))
}

fn corpus_with_parse_gap(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-search-walk-incomplete-{name}-{}-{}",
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
        "pub fn billing_invoice_total() -> u32 {\n    42\n}\n",
    )
    .unwrap();
    // Invalid UTF-8 in a `.rs` file fails extraction and records a parse gap
    // in the generation so search/ask emit `walk_incomplete`.
    std::fs::write(root.join("src/broken.rs"), [0xff, 0xfe, 0xfd]).unwrap();

    let built = run(&root, &["build", "."]);
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );
    root
}

#[test]
fn search_semantic_and_ask_text_modes_print_walk_incomplete_in_default_and_verbose() {
    let root = corpus_with_parse_gap("text");

    let cases: &[(&str, &[&str])] = &[
        ("search", &["search", "billing_invoice_total"]),
        (
            "search --semantic",
            &["search", "--semantic", "billing invoice"],
        ),
        ("ask", &["ask", "billing invoice"]),
    ];

    for (label, base_args) in cases {
        let mut json_args = base_args.to_vec();
        json_args.push("--json");
        let json_out = run(&root, &json_args);
        assert!(
            json_out.status.success(),
            "{label} --json failed: {}",
            String::from_utf8_lossy(&json_out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&json_out.stdout)
            .unwrap_or_else(|e| panic!("{label} --json invalid JSON: {e}"));
        let expected_reason = parsed["walk_incomplete"].as_str().unwrap_or_else(|| {
            panic!("{label} --json fixture should emit walk_incomplete: {parsed}")
        });

        let text_out = run(&root, base_args);
        assert!(
            text_out.status.success(),
            "{label} failed: {}",
            String::from_utf8_lossy(&text_out.stderr)
        );
        let text = String::from_utf8_lossy(&text_out.stdout);
        assert!(
            text.contains("warning:"),
            "{label} default text mode must print walk_incomplete warning, got:\n{text}"
        );
        assert!(
            text.contains("not a complete read") && text.contains("--verbose"),
            "{label} default text mode must include the coverage gap summary, got:\n{text}"
        );

        let mut verbose_args = vec!["--verbose"];
        verbose_args.extend_from_slice(base_args);
        let verbose_out = run(&root, &verbose_args);
        assert!(
            verbose_out.status.success(),
            "{label} --verbose failed: {}",
            String::from_utf8_lossy(&verbose_out.stderr)
        );
        let verbose_text = String::from_utf8_lossy(&verbose_out.stdout);
        assert!(
            verbose_text.contains(&format!("warning: {expected_reason}")),
            "{label} --verbose must print the full walk_incomplete reason.\nexpected: {expected_reason}\ngot:\n{verbose_text}"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}
