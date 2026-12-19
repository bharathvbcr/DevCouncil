use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_query::body_fts_path_for_store;

fn devmap_bin() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn tmp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-body-fts-{label}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn body_fts_sidecar_is_gated_behind_exp_flag_and_built_incrementally() {
    let dir = tmp_dir("gating");
    let repo = dir.join("repo");
    fs::create_dir_all(repo.join("src")).expect("create src");
    fs::write(
        repo.join("src/auth.rs"),
        "pub fn verify_leaked_password(secret: &str) -> bool {\n    !secret.is_empty()\n}\n",
    )
    .expect("write auth.rs");
    let db = dir.join("devmap.sqlite");
    let fts = body_fts_path_for_store(&db);

    // 1. Default `devmap build` (DEVMAP_EXP_CONTEXT_PACK unset) must NOT create `<store>.body_fts.sqlite`.
    let out = Command::new(devmap_bin())
        .env_remove("DEVMAP_EXP_CONTEXT_PACK")
        .args(["--no-daemon", "--progress", "never", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&repo)
        .output()
        .expect("run default devmap build");
    assert!(
        out.status.success(),
        "default build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !fts.exists(),
        "default devmap build must not create body FTS sidecar when DEVMAP_EXP_CONTEXT_PACK is unset"
    );

    // 2. `devmap context-pack` without DEVMAP_EXP_CONTEXT_PACK must be refused.
    let refused = Command::new(devmap_bin())
        .env_remove("DEVMAP_EXP_CONTEXT_PACK")
        .args(["--no-daemon", "--no-freshness-walk", "--db"])
        .arg(&db)
        .args(["context-pack", "verify leaked password"])
        .output()
        .expect("run gated context-pack");
    assert!(
        !refused.status.success(),
        "context-pack must fail when DEVMAP_EXP_CONTEXT_PACK is unset"
    );

    // 3. `DEVMAP_EXP_CONTEXT_PACK=1 devmap build` on an unchanged tree populates `<store>.body_fts.sqlite`.
    let exp_build = Command::new(devmap_bin())
        .env("DEVMAP_EXP_CONTEXT_PACK", "1")
        .args(["--no-daemon", "--progress", "never", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&repo)
        .output()
        .expect("run exp devmap build");
    assert!(
        exp_build.status.success(),
        "exp build failed: {}",
        String::from_utf8_lossy(&exp_build.stderr)
    );
    assert!(
        fts.is_file(),
        "DEVMAP_EXP_CONTEXT_PACK=1 devmap build must create {}",
        fts.display()
    );

    // 4. Deleting the sidecar and running `DEVMAP_EXP_CONTEXT_PACK=1 devmap context-pack` lazily rebuilds it
    //    and returns deterministic JSON across repeated runs.
    fs::remove_file(&fts).expect("remove sidecar");
    assert!(!fts.exists());

    let run1 = Command::new(devmap_bin())
        .env("DEVMAP_EXP_CONTEXT_PACK", "1")
        .args(["--no-daemon", "--no-freshness-walk", "--json", "--db"])
        .arg(&db)
        .args(["context-pack", "verify leaked password"])
        .output()
        .expect("run context-pack 1");
    assert!(
        run1.status.success(),
        "context-pack 1 failed: {}",
        String::from_utf8_lossy(&run1.stderr)
    );
    assert!(
        fts.is_file(),
        "DEVMAP_EXP_CONTEXT_PACK=1 devmap context-pack must lazily create sidecar when missing"
    );

    let run2 = Command::new(devmap_bin())
        .env("DEVMAP_EXP_CONTEXT_PACK", "1")
        .args(["--no-daemon", "--no-freshness-walk", "--json", "--db"])
        .arg(&db)
        .args(["context-pack", "verify leaked password"])
        .output()
        .expect("run context-pack 2");
    assert!(
        run2.status.success(),
        "context-pack 2 failed: {}",
        String::from_utf8_lossy(&run2.stderr)
    );
    assert_eq!(
        run1.stdout, run2.stdout,
        "repeated context-pack runs must be byte-identical"
    );

    let _ = fs::remove_dir_all(&dir);
}
