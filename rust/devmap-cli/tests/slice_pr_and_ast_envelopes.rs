//! The top-level honesty envelope of `devmap slice-pr --json` and `devmap ast --json`.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

fn fixture(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "devmap-envelope-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    root
}

fn run(root: &Path, program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
        .output()
        .expect("invocation");
    assert!(
        output.status.success(),
        "{program} {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8")
}

fn devmap(root: &Path, args: &[&str]) -> serde_json::Value {
    serde_json::from_str(&run(root, env!("CARGO_BIN_EXE_devmap"), args)).expect("JSON")
}

fn commit(root: &Path, message: &str) {
    run(root, "git", &["add", "src"]);
    run(root, "git", &["commit", "--quiet", "-m", message]);
}

fn build(root: &Path) {
    run(
        root,
        env!("CARGO_BIN_EXE_devmap"),
        &["--progress", "never", "build", "."],
    );
}

#[test]
fn an_incomplete_cone_reaches_the_slice_pr_envelope_as_the_depth_stop_it_is() {
    let root = fixture("slice-pr");
    let source = |value: u32| {
        format!(
            "def leaf():\n    return 1\n\ndef mid():\n    return leaf()\n\n\
             def entry():\n    return mid() + {value}\n"
        )
    };
    run(&root, "git", &["init", "--quiet"]);
    std::fs::write(root.join("src/chain.py"), source(0)).unwrap();
    commit(&root, "init");
    let base = run(&root, "git", &["rev-parse", "HEAD"]);
    std::fs::write(root.join("src/chain.py"), source(1)).unwrap();
    commit(&root, "change entry");
    build(&root);

    let report = devmap(
        &root,
        &["slice-pr", "--since", base.trim(), "--depth", "1", "--json"],
    );
    assert_eq!(report["complete"], false, "{report}");
    assert!(
        report["walk_incomplete"]
            .as_str()
            .is_some_and(|reason| reason.contains("stopped at depth 1")),
        "{report}"
    );
    let caveats = report["honesty"]["caveats"].as_array().expect("caveats");
    assert!(
        caveats.iter().any(|c| c["kind"] == "depth_stop"),
        "{report}"
    );
    assert!(!caveats.iter().any(|c| c["kind"] == "walk_cap"), "{report}");
    assert!(report["source_freshness"].is_object(), "{report}");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn ast_json_carries_freshness_honesty_and_the_repository_it_answered_for() {
    let root = fixture("ast");
    std::fs::write(root.join("src/a.py"), "def alpha():\n    return 1\n").unwrap();
    std::fs::write(root.join("src/prog.cob"), "IDENTIFICATION DIVISION.\n").unwrap();
    build(&root);

    for args in [
        &["ast", "no-such-symbol", "--json"][..],
        &["ast", "--facets", "--json"][..],
    ] {
        let answer = devmap(&root, args);
        assert!(answer["source_freshness"].is_object(), "{answer}");
        assert!(
            answer["walk_incomplete"]
                .as_str()
                .is_some_and(|reason| !reason.is_empty()),
            "{answer}"
        );
        assert!(
            answer["honesty"]["caveats"]
                .as_array()
                .is_some_and(|caveats| !caveats.is_empty()),
            "{answer}"
        );
        assert_eq!(answer["index_state"], "ready", "{answer}");
        assert!(answer["repository"].is_object(), "{answer}");
    }

    let _ = std::fs::remove_dir_all(&root);
}
