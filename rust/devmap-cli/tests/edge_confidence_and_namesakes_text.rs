//! Text-mode CLI output for edge commands (`impact`, `deps`, `trace`,
//! `neighbors`) surfaces per-edge confidence, resolution tier labels,
//! unfiltered rung summaries when non-deterministic edges are present, and
//! `unresolved_namesakes` candidate sites while preserving secret-path
//! redaction.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run(root: &Path, args: &[&str]) -> Output {
    let output = Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"));
    assert!(
        output.status.success(),
        "devmap {args:?} failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn run_text(root: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&run(root, args).stdout).into_owned()
}

fn scratch(name: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "devmap-edge-conf-text-{name}-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn mixed_rung_corpus(name: &str) -> PathBuf {
    let root = scratch(name);
    std::fs::write(root.join("lib_a.py"), "def shared():\n    return 1\n").unwrap();
    std::fs::write(root.join("lib_b.py"), "def shared():\n    return 2\n").unwrap();
    std::fs::write(
        root.join("app.py"),
        "def helper():\n    return shared()\n\n\ndef main():\n    return helper()\n",
    )
    .unwrap();
    let _ = run(&root, &["build", "."]);
    common::add_dispatch_edges(
        &root,
        &devmap_extract::paths::store_path(&root),
        &["lib_a.py", "lib_b.py", "app.py"],
    );
    root
}

#[test]
fn text_output_renders_edge_confidence_resolution_tier_and_unfiltered_rungs() {
    let root = mixed_rung_corpus("mixed-rungs");

    // Unfiltered `trace` shows both deterministic and speculative edges with
    // their confidence scores and resolution tiers, plus a rung summary line
    // (without `--min-rung hid`).
    let trace_open = run_text(&root, &["trace", "app.py::main"]);
    assert!(
        trace_open.contains("[1.00 SameFile]"),
        "deterministic edge must show confidence and SameFile tier:\n{trace_open}"
    );
    assert!(
        trace_open.contains("[0.20 LanguageServerDispatch]"),
        "speculative edge must show confidence and LanguageServerDispatch tier:\n{trace_open}"
    );
    assert!(
        trace_open.contains("rungs: deterministic "),
        "unfiltered mixed-rung output must include a rung summary:\n{trace_open}"
    );
    assert!(
        !trace_open.contains("--min-rung hid"),
        "unfiltered output must not claim --min-rung hid edges:\n{trace_open}"
    );

    // Filtered `trace --min-rung deterministic` hides speculative edges and
    // reports the filtering cost with `--min-rung hid`.
    let trace_filtered = run_text(
        &root,
        &["trace", "app.py::main", "--min-rung", "deterministic"],
    );
    assert!(
        trace_filtered.contains("[1.00 SameFile]"),
        "{trace_filtered}"
    );
    assert!(
        !trace_filtered.contains("LanguageServerDispatch"),
        "speculative edge should be filtered out:\n{trace_filtered}"
    );
    assert!(
        trace_filtered.contains("--min-rung hid"),
        "filtered output must report --min-rung hid:\n{trace_filtered}"
    );

    // `deps`, `impact`, and `neighbors` all route through `emit_edges` and
    // display per-edge confidence and resolution tier.
    let deps = run_text(&root, &["deps", "app.py"]);
    assert!(deps.contains("[1.00 SameFile]"), "{deps}");
    assert!(deps.contains("[0.20 LanguageServerDispatch]"), "{deps}");

    let impact = run_text(&root, &["impact", "lib_a.py::shared"]);
    assert!(impact.contains("[0.20 LanguageServerDispatch]"), "{impact}");

    let neighbors = run_text(&root, &["neighbors", "app.py::helper"]);
    assert!(neighbors.contains("[1.00 SameFile]"), "{neighbors}");
    assert!(
        neighbors.contains("[0.20 LanguageServerDispatch]"),
        "{neighbors}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn text_output_renders_unresolved_namesakes_and_redacts_secret_path_receivers() {
    const RECEIVER_TOKEN: &str = "rcvtoken_text_93";
    const SECRET_RECEIVER_TOKEN: &str = "secrettoken_text_97";

    let root = scratch("namesakes");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(
        root.join("src/recv.rs"),
        format!(
            "pub fn resolve_with(v: u8) -> u8 {{\n    v\n}}\n\n\
             pub fn plain(v: u8) -> u8 {{\n    \
             External {{ key: \"{RECEIVER_TOKEN}\" }}.resolve_with(v)\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        root.join("secrets/keys.rs"),
        format!(
            "pub fn unseal() -> u8 {{\n    \
             Vault {{ token: \"{SECRET_RECEIVER_TOKEN}\" }}.resolve_with(1)\n}}\n"
        ),
    )
    .unwrap();

    let _ = run(&root, &["build", "."]);
    let impact_text = run_text(&root, &["impact", "resolve_with"]);

    assert!(
        impact_text.contains("unresolved namesakes ("),
        "impact text output must render unresolved namesakes section:\n{impact_text}"
    );
    assert!(
        impact_text.contains("src/recv.rs::plain")
            && impact_text.contains("resolve_with")
            && impact_text.contains("receiver=")
            && impact_text.contains(RECEIVER_TOKEN),
        "ordinary unresolved site must show source, callee, and receiver:\n{impact_text}"
    );
    assert!(
        impact_text.contains("secrets/keys.rs::unseal")
            && impact_text.contains("[receiver withheld: secret_path]"),
        "secret-path unresolved site must show withheld marker:\n{impact_text}"
    );
    assert!(
        !impact_text.contains(SECRET_RECEIVER_TOKEN),
        "secret-path receiver text must never leak into CLI text output:\n{impact_text}"
    );

    let _ = std::fs::remove_dir_all(&root);

    // Clean deterministic repo without unresolved namesakes omits the section
    // and stays quiet on rungs.
    let clean = scratch("clean");
    std::fs::write(
        clean.join("app.py"),
        "def leaf():\n    return 1\n\n\ndef main():\n    return leaf()\n",
    )
    .unwrap();
    let _ = run(&clean, &["build", "."]);
    let clean_impact = run_text(&clean, &["impact", "app.py::leaf"]);
    assert!(clean_impact.contains("[1.00 SameFile]"), "{clean_impact}");
    assert!(
        !clean_impact.contains("unresolved namesakes"),
        "clean repo must omit unresolved namesakes section:\n{clean_impact}"
    );
    assert!(
        !clean_impact.contains("rungs:"),
        "deterministic-only unfiltered repo must omit rungs summary:\n{clean_impact}"
    );

    let _ = std::fs::remove_dir_all(&clean);
}
