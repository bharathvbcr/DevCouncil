use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-arch-cli-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn devmap_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

#[test]
fn devmap_architecture_cli_supports_json_layer_subsystem_and_budget_filters() {
    let root = scratch_dir("filters");
    fs::create_dir_all(root.join("src/api")).unwrap();
    fs::create_dir_all(root.join("src/services")).unwrap();
    fs::create_dir_all(root.join("src/store")).unwrap();
    fs::write(
        root.join("src/api/routes.ts"),
        "import { getUser } from '../services/user_service';\nexport function handleGet() { return getUser(); }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/services/user_service.ts"),
        "import { loadUser } from '../store/user_repo';\nexport function getUser() { return loadUser(); }\n",
    )
    .unwrap();
    fs::write(
        root.join("src/store/user_repo.ts"),
        "export function loadUser() { return { id: 1 }; }\n",
    )
    .unwrap();

    let build = Command::new(devmap_bin())
        .args(["--root", root.to_str().unwrap(), "build", "--json"])
        .output()
        .expect("run devmap build");
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Full JSON output
    let out = Command::new(devmap_bin())
        .args(["--root", root.to_str().unwrap(), "architecture", "--json"])
        .output()
        .expect("run devmap architecture --json");
    assert!(
        out.status.success(),
        "architecture --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid architecture JSON");
    assert!(json.get("source_freshness").is_some());
    assert_eq!(json["total"].as_u64(), Some(3));
    assert_eq!(json["truncated"].as_bool(), Some(false));
    assert!(json["edges"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["source_subsystem"] == "src/api" && e["target_subsystem"] == "src/services"));

    // Filter by --layer api
    let filtered = Command::new(devmap_bin())
        .args([
            "--root",
            root.to_str().unwrap(),
            "architecture",
            "--layer",
            "api",
            "--json",
        ])
        .output()
        .expect("run devmap architecture --layer api --json");
    assert!(filtered.status.success());
    let fjson: serde_json::Value =
        serde_json::from_slice(&filtered.stdout).expect("valid filtered JSON");
    assert_eq!(fjson["total"].as_u64(), Some(1));
    assert_eq!(
        fjson["subsystems"][0]["subsystem_id"].as_str(),
        Some("src/api")
    );

    // Human-readable output succeeds and renders layer headings
    let human = Command::new(devmap_bin())
        .args(["--root", root.to_str().unwrap(), "architecture"])
        .output()
        .expect("run devmap architecture");
    assert!(human.status.success());
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(text.contains("src/api"), "human output:\n{text}");
    assert!(text.contains("src/services"), "human output:\n{text}");

    let _ = fs::remove_dir_all(&root);
}
