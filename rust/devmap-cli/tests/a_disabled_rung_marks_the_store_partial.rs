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

#[test]
fn disabled_rung_build_does_not_poison_subsequent_normal_reuse_build() {
    let dir = project("reuse-recover");
    let db = dir.join("devmap.sqlite");
    fs::write(
        dir.join("src/a.rs"),
        "pub struct Typ;\nimpl Typ { pub fn new() -> u8 { 1 } }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/b.rs"),
        "use crate::a::Typ;\npub trait Tr { fn new() -> u8; }\nimpl Tr for Typ { fn new() -> u8 { 2 } }\n",
    )
    .unwrap();
    fs::write(
        dir.join("src/lib.rs"),
        "mod a;\nmod b;\nuse crate::a::Typ;\nuse crate::b::Tr;\npub fn caller() -> u8 { Typ::new() }\n",
    )
    .unwrap();
    fs::write(dir.join("src/other.rs"), "pub fn touch() -> u8 { 1 }\n").unwrap();

    // 1. Degraded build with DEVMAP_DISABLE_RUNG=rust_type_path
    let mut degraded = Command::new(bin());
    degraded
        .args(["--json", "build", "--db"])
        .arg(&db)
        .arg(&dir)
        .env("DEVMAP_DISABLE_RUNG", "rust_type_path");
    assert!(degraded.output().expect("spawn").status.success());

    // 2. Edit an unrelated file and run a normal build (without DEVMAP_DISABLE_RUNG)
    fs::write(dir.join("src/other.rs"), "pub fn touch() -> u8 { 2 }\n").unwrap();
    let mut normal = Command::new(bin());
    normal
        .args(["--json", "build", "--db"])
        .arg(&db)
        .arg(&dir)
        .env_remove("DEVMAP_DISABLE_RUNG");
    assert!(normal.output().expect("spawn").status.success());

    let status_out = Command::new(bin())
        .args(["--json", "status", "--db"])
        .arg(&db)
        .output()
        .expect("spawn status");
    let status: serde_json::Value =
        serde_json::from_slice(&status_out.stdout).expect("status json");
    assert!(
        status["degraded_reason"].is_null(),
        "normal build after degraded build must clear degraded_reason: {status}"
    );

    let explore_out = Command::new(bin())
        .args(["--json", "explore", "src/a.rs::Typ.new", "--db"])
        .arg(&db)
        .output()
        .expect("spawn explore");
    let explore: serde_json::Value =
        serde_json::from_slice(&explore_out.stdout).expect("explore json");
    assert_eq!(
        explore["definitions"]["items"][0]["callers"]["total"].as_u64(),
        Some(1),
        "normal build must recover Typ::new edge instead of reusing degraded cache: {explore}"
    );
}
