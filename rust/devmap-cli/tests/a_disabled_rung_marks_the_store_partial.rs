//! `DEVMAP_DISABLE_RUNG` is a measurement instrument: a store built with a rung
//! off reports itself degraded, with the reason, so it can never pass as real.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_devmap"))
}

fn project(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-rung-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "pub fn one() -> u8 {\n    two()\n}\npub fn two() -> u8 {\n    2\n}\n",
    )
    .unwrap();
    dir
}

fn degraded_reason(dir: &Path, disable: Option<&str>) -> String {
    let db = dir.join("devmap.sqlite");
    let mut build = Command::new(bin());
    build.args(["--json", "build", "--db"]).arg(&db).arg(dir);
    build.env_remove("DEVMAP_DISABLE_RUNG");
    if let Some(name) = disable {
        build.env("DEVMAP_DISABLE_RUNG", name);
    }
    let built = build.output().expect("spawn build");
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let status = Command::new(bin())
        .args(["--json", "status", "--db"])
        .arg(&db)
        .output()
        .expect("spawn status");
    let value: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status json");
    value["degraded_reason"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn a_store_built_with_a_rung_off_says_so_and_a_real_one_does_not() {
    let real = degraded_reason(&project("real"), None);
    assert!(
        !real.contains("DEVMAP_DISABLE_RUNG"),
        "a real build carries no such reason: {real:?}"
    );
    let measured = degraded_reason(&project("off"), Some("rust_type_path"));
    assert!(
        measured.contains("rung `rust_type_path` disabled by `DEVMAP_DISABLE_RUNG`"),
        "got {measured:?}"
    );
}
