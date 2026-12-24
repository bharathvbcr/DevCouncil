//! Parity and manifest-freshness tests across `devmap build` and `Daemon`.
//!
//! Verifies:
//! 1. Cold `devmap build` and `Daemon::drain_pending_once()` persist identical
//!    SQLite package manifest rows and fingerprints.
//! 2. Editing a manifest (`Cargo.toml`, `go.mod`, or `package.json`) without
//!    touching any source file triggers a new generation instead of an
//!    identical-tree restamp in BOTH `devmap build` and `Daemon`.
//! 3. Packages under policy-excluded directories are persisted by neither, and
//!    rows an older build stored for them are cleaned by the next build or drain.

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
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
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

fn contaminate_store_with_testdata_package(db: &Path, gen_id: i64) {
    let conn = rusqlite::Connection::open(db).expect("open sqlite db for contamination");
    conn.execute(
        "INSERT INTO generation_packages
         (generation_id, package_id, name, ecosystem, root_dir, manifest_path, is_root)
         VALUES (?1, 'swift:testdata/accuracy/swift_pkg', 'SwiftFixture', 'swift',
                 'testdata/accuracy/swift_pkg', 'testdata/accuracy/swift_pkg/Package.swift', 0)",
        rusqlite::params![gen_id],
    )
    .expect("insert contaminated package");
    conn.execute(
        "INSERT INTO generation_package_members
         (generation_id, package_id, member_prefix)
         VALUES (?1, 'swift:testdata/accuracy/swift_pkg', 'testdata/accuracy/swift_pkg/Sources/')",
        rusqlite::params![gen_id],
    )
    .expect("insert contaminated member");
    conn.execute(
        "INSERT INTO generation_package_deps
         (generation_id, package_id, target_name, target_package_id, dep_kind)
         VALUES (?1, 'swift:testdata/accuracy/swift_pkg', 'Core', NULL, 'normal')",
        rusqlite::params![gen_id],
    )
    .expect("insert contaminated dep");
    // The refusal an older build recorded for a broken fixture manifest.
    conn.execute(
        "INSERT INTO generation_coverage_gaps (generation_id, gap, path, reason)
         VALUES (?1, ?2, 'testdata/broken/go.mod', 'could not be parsed')",
        rusqlite::params![gen_id, devmap_store::GAP_DISCOVERY_REFUSED],
    )
    .expect("insert contaminated refusal");
}

#[test]
fn warm_build_and_daemon_clean_contaminated_testdata_packages_via_fingerprint() {
    let root = scratch_dir("testdata-cleanup");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    // Real project package.
    write(
        &repo,
        "crates/app/Cargo.toml",
        "[package]\nname = \"real_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&repo, "crates/app/src/main.rs", "fn main() {}\n");

    // Excluded testdata fixtures that must never enter generation_packages.
    write(
        &repo,
        "testdata/accuracy/swift_pkg/Package.swift",
        "// swift-tools-version:5.9\nimport PackageDescription\nlet package = Package(name: \"SwiftFixture\", targets: [.target(name: \"SwiftFixture\")])\n",
    );
    write(
        &repo,
        "testdata/accuracy/swift_pkg/Sources/SwiftFixture/App.swift",
        "struct App {}\n",
    );
    write(
        &repo,
        "testdata/accuracy/gradle_pkg/settings.gradle",
        "rootProject.name = 'fixture'\ninclude ':app'\n",
    );
    write(&repo, "testdata/broken/go.mod", "// no module line\n");
    write(
        &repo,
        "testdata/accuracy/rust_pkg/Cargo.toml",
        "[package]\nname = \"fixture_rust\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(
        &repo,
        "testdata/accuracy/rust_pkg/src/lib.rs",
        "pub fn fixture() {}\n",
    );

    // 1. Cold build and daemon drain both omit testdata packages.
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
    assert_eq!(cli_pkgs, daemon_pkgs);
    assert!(
        cli_pkgs.package_by_id("rust:crates/app").is_some(),
        "real package must be persisted: {cli_pkgs:?}"
    );
    assert!(
        cli_pkgs
            .packages
            .iter()
            .all(|pkg| !pkg.root_dir.contains("testdata")
                && pkg.ecosystem != "swift"
                && pkg.ecosystem != "gradle"),
        "cold build must not persist testdata, swift, or gradle fixture packages: {:?}",
        cli_pkgs.packages
    );

    // 2. Simulate pre-fix contaminated SQLite stores (e.g. upgraded from an older binary).
    let cli_gen_before = cli_store.latest_generation_id().unwrap().unwrap();
    let daemon_gen_before = daemon_store.latest_generation_id().unwrap().unwrap();
    contaminate_store_with_testdata_package(&cli_db, i64::from(cli_gen_before));
    contaminate_store_with_testdata_package(&daemon_db, i64::from(daemon_gen_before));

    assert!(
        cli_store
            .latest_package_manifests()
            .unwrap()
            .package_by_id("swift:testdata/accuracy/swift_pkg")
            .is_some(),
        "precondition: cli store must contain contaminated fixture row"
    );
    assert!(
        daemon_store
            .latest_package_manifests()
            .unwrap()
            .package_by_id("swift:testdata/accuracy/swift_pkg")
            .is_some(),
        "precondition: daemon store must contain contaminated fixture row"
    );

    // 3. Warm `devmap build` detects the fingerprint mismatch and rewrites clean tables.
    run_build(&repo, &cli_db);
    let cli_gen_after = cli_store.latest_generation_id().unwrap().unwrap();
    assert!(
        cli_gen_after > cli_gen_before,
        "warm build must commit a new generation when package_manifests.fingerprint differs"
    );
    let cli_cleaned = cli_store.latest_package_manifests().unwrap();
    assert_eq!(
        cli_cleaned, cli_pkgs,
        "warm build must restore clean PackageManifestSet"
    );
    assert!(
        cli_store.latest_discovery_refusals().unwrap().is_empty(),
        "warm build must drop the refusal of an excluded manifest"
    );

    // 4. Daemon drain detects the fingerprint mismatch and rewrites clean tables.
    daemon_store
        .enqueue_pending_paths(&["crates/app/src/main.rs".to_string()])
        .unwrap();
    daemon.drain_pending_batch().unwrap();
    let daemon_gen_after = daemon_store.latest_generation_id().unwrap().unwrap();
    assert!(
        daemon_gen_after > daemon_gen_before,
        "daemon drain must commit a new generation when package_manifests.fingerprint differs"
    );
    let daemon_cleaned = daemon_store.latest_package_manifests().unwrap();
    assert_eq!(
        daemon_cleaned, daemon_pkgs,
        "daemon drain must restore clean PackageManifestSet"
    );
    assert!(
        daemon_store.latest_discovery_refusals().unwrap().is_empty(),
        "daemon drain must not carry the refusal of an excluded manifest forward"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=devmap",
            "-c",
            "user.email=devmap@example.invalid",
        ])
        .args(args)
        .output()
        .expect("invoke git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The drain drops a stored refusal only when an excluded directory holds it.
/// A refusal whose own name merely looks like one — a tracked symlink called
/// `build` that leaves the repository — is a gap a full walk reports, so the
/// drain has to keep reporting it.
#[cfg(unix)]
#[test]
fn daemon_drain_keeps_the_refusal_of_a_tracked_symlink_named_like_an_excluded_dir() {
    let root = scratch_dir("symlink-named-build");
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(root.join("outside")).unwrap();
    write(&root, "outside/escaped.py", "def escaped():\n    pass\n");
    write(&repo, "app/main.py", "def main():\n    pass\n");
    std::os::unix::fs::symlink("../outside", repo.join("build")).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);

    let db = root.join("devmap.db");
    run_build(&repo, &db);
    let store = Store::open(&db).unwrap();
    let refused = |store: &Store| -> Vec<String> {
        store
            .latest_discovery_refusals()
            .unwrap()
            .into_iter()
            .map(|refusal| refusal.path)
            .collect()
    };
    assert_eq!(
        refused(&store),
        vec!["build".to_string()],
        "precondition: the full walk refuses the escaping symlink"
    );

    write(&repo, "app/main.py", "def main():\n    return 1\n");
    let generation_before = store.latest_generation_id().unwrap().unwrap();
    let daemon = Daemon::new(Store::open(&db).unwrap(), repo.clone());
    store
        .enqueue_pending_paths(&["app/main.py".to_string()])
        .unwrap();
    daemon.drain_pending_batch().unwrap();
    assert!(
        store.latest_generation_id().unwrap().unwrap() > generation_before,
        "the drain must commit the edit"
    );
    assert_eq!(
        refused(&store),
        vec!["build".to_string()],
        "the drain must carry the symlink's refusal forward"
    );
    assert!(
        store.latest_generation_matches_working_tree().unwrap(),
        "the drained inventory must agree with a full walk"
    );

    let _ = std::fs::remove_dir_all(&root);
}
