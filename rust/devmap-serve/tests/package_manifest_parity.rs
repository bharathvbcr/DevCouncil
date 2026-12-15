//! Parity and manifest-freshness tests across `devmap build` and `Daemon`.
//!
//! Verifies:
//! 1. Cold `devmap build` and `Daemon::drain_pending_once()` persist identical
//!    SQLite package manifest rows and fingerprints.
//! 2. Editing a manifest (`Cargo.toml`, `go.mod`, or `package.json`) without
//!    touching any source file triggers a new generation instead of an
//!    identical-tree restamp in BOTH `devmap build` and `Daemon`.

use devmap_serve::Daemon;
use devmap_store::Store;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

fn scratch_dir(name: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "devmap-pkg-parity-{name}-{}-{stamp}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn write(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(full, content).unwrap();
}

fn devmap_bin() -> PathBuf {
    let mut dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    for _ in 0..5 {
        let candidate = dir.join("devmap");
        if candidate.is_file() {
            return candidate;
        }
        if !dir.pop() {
            break;
        }
    }
    panic!("devmap binary not found above test executable; run `cargo build -p devmap-cli` first");
}

fn run_build(repo: &Path, db: &Path) {
    let out = Command::new(devmap_bin())
        .args([
            "build",
            repo.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
        ])
        .output()
        .expect("invoke devmap build");
    assert!(
        out.status.success(),
        "devmap build failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn build_and_daemon_persist_identical_packages_and_rebuild_on_manifest_edits() {
    let root = scratch_dir("parity");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    // Mixed workspace: Rust crates + Go module + Node workspace package.
    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/core\", \"crates/app\"]\n",
    );
    write(
        &repo,
        "crates/core/Cargo.toml",
        "[package]\nname = \"core_lib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "crates/core/src/lib.rs",
        "pub fn value() -> i32 { 1 }\n",
    );
    write(
        &repo,
        "crates/app/Cargo.toml",
        "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&repo, "crates/app/src/main.rs", "fn main() {}\n");
    write(
        &repo,
        "services/api/go.mod",
        "module example.com/api\n\ngo 1.22\n",
    );
    write(
        &repo,
        "services/api/main.go",
        "package main\nfunc main() {}\n",
    );
    write(
        &repo,
        "web/package.json",
        "{\n  \"name\": \"web-app\",\n  \"workspaces\": [\"packages/*\"]\n}\n",
    );
    write(
        &repo,
        "web/packages/ui/package.json",
        "{\n  \"name\": \"@web/ui\"\n}\n",
    );
    write(
        &repo,
        "web/packages/ui/index.ts",
        "export const widget = 1;\n",
    );

    // 1. Cold `devmap build` vs fresh Daemon drain must persist identical package rows.
    let cli_db = root.join("cli.db");
    run_build(&repo, &cli_db);

    let daemon_db = root.join("daemon.db");
    let daemon = Daemon::new(Store::open(&daemon_db).unwrap(), repo.clone());
    let daemon_store = Store::open(&daemon_db).unwrap();
    daemon_store
        .enqueue_pending_paths(&["crates/app/src/main.rs".to_string()])
        .unwrap();
    daemon.drain_pending_batch().unwrap();

    let cli_store = Store::open(&cli_db).unwrap();
    let cli_pkgs = cli_store.latest_package_manifests().unwrap();
    let daemon_pkgs = daemon_store.latest_package_manifests().unwrap();
    assert_eq!(
        cli_pkgs, daemon_pkgs,
        "cold build and daemon drain must persist identical PackageManifestSet rows"
    );
    assert!(
        cli_pkgs.package_by_id("rust:crates/app").is_some(),
        "rust:crates/app must be persisted"
    );
    assert!(
        cli_pkgs.package_by_id("go:services/api").is_some(),
        "go:services/api must be persisted"
    );

    let cli_gen_before = cli_store.latest_generation_id().unwrap().unwrap();
    let daemon_gen_before = daemon_store.latest_generation_id().unwrap().unwrap();

    // 2. Edit Cargo.toml (add internal dependency) WITHOUT touching any source file.
    // Both warm `devmap build` and `Daemon::drain_pending_batch()` must commit a new generation.
    write(
        &repo,
        "crates/app/Cargo.toml",
        "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ncore_lib = { path = \"../core\" }\n",
    );

    run_build(&repo, &cli_db);
    let cli_gen_after_cargo = cli_store.latest_generation_id().unwrap().unwrap();
    assert!(
        cli_gen_after_cargo > cli_gen_before,
        "warm devmap build must create a new generation on Cargo.toml edit (before={cli_gen_before}, after={cli_gen_after_cargo})"
    );
    assert_eq!(
        cli_store
            .latest_package_manifests()
            .unwrap()
            .dependents_of("rust:crates/core")
            .len(),
        1
    );

    daemon_store
        .enqueue_pending_paths(&["crates/app/Cargo.toml".to_string()])
        .unwrap();
    daemon.drain_pending_batch().unwrap();
    let daemon_gen_after_cargo = daemon_store.latest_generation_id().unwrap().unwrap();
    assert!(
        daemon_gen_after_cargo > daemon_gen_before,
        "daemon drain must create a new generation on Cargo.toml edit (before={daemon_gen_before}, after={daemon_gen_after_cargo})"
    );
    assert_eq!(
        cli_store.latest_package_manifests().unwrap(),
        daemon_store.latest_package_manifests().unwrap()
    );

    // 3. Edit go.mod (rename module) without touching any .go file.
    write(
        &repo,
        "services/api/go.mod",
        "module example.com/api-v2\n\ngo 1.22\n",
    );
    run_build(&repo, &cli_db);
    let cli_gen_after_go = cli_store.latest_generation_id().unwrap().unwrap();
    assert!(
        cli_gen_after_go > cli_gen_after_cargo,
        "warm devmap build must create a new generation on go.mod edit"
    );
    daemon_store
        .enqueue_pending_paths(&["services/api/go.mod".to_string()])
        .unwrap();
    daemon.drain_pending_batch().unwrap();
    let daemon_gen_after_go = daemon_store.latest_generation_id().unwrap().unwrap();
    assert!(
        daemon_gen_after_go > daemon_gen_after_cargo,
        "daemon drain must create a new generation on go.mod edit"
    );

    // 4. Edit package.json (rename workspace package) without touching any .ts file.
    write(
        &repo,
        "web/packages/ui/package.json",
        "{\n  \"name\": \"@web/ui-v2\"\n}\n",
    );
    run_build(&repo, &cli_db);
    let cli_gen_after_pkg = cli_store.latest_generation_id().unwrap().unwrap();
    assert!(
        cli_gen_after_pkg > cli_gen_after_go,
        "warm devmap build must create a new generation on package.json edit"
    );
    daemon_store
        .enqueue_pending_paths(&["web/packages/ui/package.json".to_string()])
        .unwrap();
    daemon.drain_pending_batch().unwrap();
    let daemon_gen_after_pkg = daemon_store.latest_generation_id().unwrap().unwrap();
    assert!(
        daemon_gen_after_pkg > daemon_gen_after_go,
        "daemon drain must create a new generation on package.json edit"
    );
    assert_eq!(
        cli_store.latest_package_manifests().unwrap(),
        daemon_store.latest_package_manifests().unwrap()
    );

    let _ = std::fs::remove_dir_all(&root);
}
