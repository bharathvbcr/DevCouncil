//! End-to-end CLI parity test verifying that `devmap build .` materializes a
//! CSR v2 sidecar, read-only stores map it directly, and cold `impact` /
//! `affected` JSON answers are byte-identical with CSR v2 present, missing,
//! or corrupt.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use devmap_extract::paths::store_path;
use devmap_store::Store;

fn devmap() -> &'static str {
    env!("CARGO_BIN_EXE_devmap")
}

fn temp_repo(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let seq = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-cli-csr-v2-{tag}-{}-{stamp}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).unwrap();
    let root = root.canonicalize().unwrap();
    fs::write(root.join("src/base.py"), "def leaf(x):\n    return x + 1\n").unwrap();
    fs::write(
        root.join("src/mid.py"),
        "from base import leaf\n\ndef middle(x):\n    return leaf(x) * 2\n",
    )
    .unwrap();
    fs::write(
        root.join("src/app.py"),
        "from mid import middle\n\ndef entry():\n    return middle(7)\n",
    )
    .unwrap();
    root
}

fn run_cli(root: &Path, args: &[&str]) -> String {
    let out = Command::new(devmap())
        .current_dir(root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .args(["--json", "--progress", "never", "--no-freshness-walk"])
        .args(args)
        .output()
        .expect("run devmap");
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("utf-8 stdout")
}

#[test]
fn cli_build_materializes_csr_v2_and_cold_queries_match_across_sidecar_states() {
    let root = temp_repo("parity");
    let built = Command::new(devmap())
        .current_dir(&root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .args(["--progress", "never", "build", "."])
        .output()
        .expect("run build");
    assert!(
        built.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&built.stderr)
    );

    let db_path = store_path(&root);
    let csr_path = Store::csr_sidecar_path(&db_path);
    assert!(
        csr_path.is_file(),
        "devmap build must materialize .csr sidecar next to devmap.sqlite"
    );

    // Read-only open must map the CSR v2 sidecar directly.
    {
        let ro = Store::open_read_only(&db_path).unwrap();
        let reader = ro
            .open_latest_csr_sidecar()
            .unwrap()
            .expect("v2 CSR sidecar should open");
        assert!(reader.is_v2());
        let (_, edges) = ro.generation_edges_with_id().unwrap().unwrap();
        assert!(edges.is_mmap_backed());
    }

    // 1. Cold CLI queries with CSR v2 present.
    let impact_mmap = run_cli(&root, &["impact", "leaf"]);
    let affected_mmap = run_cli(&root, &["affected", "src/base.py"]);

    // 2. Delete sidecar -> byte-identical JSON, and CLI read never recreates sidecar.
    fs::remove_file(&csr_path).unwrap();
    let impact_sql = run_cli(&root, &["impact", "leaf"]);
    let affected_sql = run_cli(&root, &["affected", "src/base.py"]);
    assert!(
        !csr_path.exists(),
        "read-only CLI query must not recreate missing .csr sidecar"
    );
    assert_eq!(impact_mmap, impact_sql, "impact JSON differed without .csr");
    assert_eq!(
        affected_mmap, affected_sql,
        "affected JSON differed without .csr"
    );

    // 3. Corrupt sidecar -> byte-identical JSON fallback.
    fs::write(&csr_path, b"NOT_A_VALID_CSR_FILE").unwrap();
    let impact_corrupt = run_cli(&root, &["impact", "leaf"]);
    let affected_corrupt = run_cli(&root, &["affected", "src/base.py"]);
    assert_eq!(
        impact_mmap, impact_corrupt,
        "impact JSON differed with corrupt .csr"
    );
    assert_eq!(
        affected_mmap, affected_corrupt,
        "affected JSON differed with corrupt .csr"
    );

    let _ = fs::remove_dir_all(&root);
}
