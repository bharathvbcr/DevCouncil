//! End-to-end CLI integration tests for `devmap federate clones` and `devmap federate dead`.

use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

static SEQUENCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn scratch(tag: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "devmap-federate-clones-dead-{tag}-{seq}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn index_repo(repo: &Path) {
    let db = devmap_extract::paths::store_path(repo);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let extractions = devmap_extract::extract_tree(repo).unwrap();
    let resolution = Resolver::new().resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
}

fn devmap_json(args: &[&str]) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "devmap {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "devmap {args:?} did not print JSON ({error}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

#[test]
fn federate_clones_and_dead_cli_report_cross_repo_groups_and_direct_consumers() {
    let root = scratch("cli");
    let lib_repo = root.join("billing-lib");
    let svc_repo = root.join("checkout-svc");
    std::fs::create_dir_all(&lib_repo).unwrap();
    std::fs::create_dir_all(&svc_repo).unwrap();

    let shared_body = r#"
func ComputeDiscount(items []int, floor int) int {
    sum := 0
    for _, item := range items {
        if item > floor {
            sum += item * 2
        } else if item < 0 {
            sum -= item
        } else {
            sum += item + 1
        }
    }
    return sum
}
"#;
    std::fs::write(
        lib_repo.join("go.mod"),
        "module acme.dev/billing\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(
        lib_repo.join("invoice.go"),
        format!(
            "package billing\n\nfunc CalculateInvoiceTotal(cents int) int {{ return cents }}\n\nfunc OrphanedExport(x int) int {{ return x }}\n{shared_body}"
        ),
    )
    .unwrap();
    index_repo(&lib_repo);

    std::fs::write(
        svc_repo.join("go.mod"),
        "module acme.dev/checkout\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(
        svc_repo.join("charge.go"),
        format!(
            "package checkout\n\nimport \"acme.dev/billing\"\n\nfunc Charge() int {{ return billing.CalculateInvoiceTotal(100) }}\n{shared_body}"
        ),
    )
    .unwrap();
    index_repo(&svc_repo);

    let ws_path = root.join("workspace.json");
    std::fs::write(
        &ws_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "repos": [
                {"name": "billing-lib", "root": lib_repo},
                {"name": "checkout-svc", "root": svc_repo}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let ws = ws_path.to_string_lossy().to_string();

    let clones = devmap_json(&[
        "federate",
        "clones",
        "--workspace",
        &ws,
        "--cross-repo-only",
    ]);
    assert_eq!(clones["repos_queried"], serde_json::json!(2), "{clones}");
    assert_eq!(
        clones["walk_incomplete"],
        serde_json::json!(false),
        "{clones}"
    );
    let groups = clones["groups"].as_array().unwrap();
    assert!(
        groups
            .iter()
            .any(|g| g["cross_repo"] == serde_json::json!(true)),
        "expected cross-repo clone group: {clones}"
    );

    // Ported from #367's `--repo` / `symbols` shape to #368's report, which
    // the merge kept: `--source-repo`, `active_exports` / `unused_exports`.
    let dead = devmap_json(&[
        "federate",
        "dead",
        "--workspace",
        &ws,
        "--source-repo",
        "billing-lib",
    ]);
    assert_eq!(dead["repos_queried"], serde_json::json!(2), "{dead}");
    let named = |list: &str, name: &str| -> serde_json::Value {
        dead[list]
            .as_array()
            .unwrap_or_else(|| panic!("{list} missing: {dead}"))
            .iter()
            .find(|s| s["symbol_name"].as_str().is_some_and(|n| n.contains(name)))
            .cloned()
            .unwrap_or_else(|| panic!("{name} missing from {list}: {dead}"))
    };
    let used = named("active_exports", "CalculateInvoiceTotal");
    assert_eq!(used["status"], serde_json::json!("used_direct"), "{used}");
    assert_eq!(used["confirmed_dead"], serde_json::json!(false), "{used}");
    let consumers = used["consumers"].as_array().cloned().unwrap_or_default();
    assert_eq!(consumers.len(), 1, "{used}");
    assert_eq!(
        consumers[0]["repo"],
        serde_json::json!("checkout-svc"),
        "{used}"
    );
    assert_eq!(
        consumers[0]["kind"],
        serde_json::json!("direct_import"),
        "{used}"
    );

    let unused = named("unused_exports", "OrphanedExport");
    assert!(
        unused["consumers"]
            .as_array()
            .is_none_or(|consumers| consumers.is_empty()),
        "{unused}"
    );
    assert_ne!(
        unused["status"],
        serde_json::json!("used_direct"),
        "{unused}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
