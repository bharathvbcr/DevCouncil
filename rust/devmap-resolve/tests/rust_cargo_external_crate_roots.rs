//! Integration tests for seeding per-package Cargo external crate roots into
//! `Resolver::external_module_roots`.

use devmap_extract::gomod::parse_cargo_manifest;
use devmap_extract::{
    extract_file, ProjectManifests, RustCrateManifest, RustDependency, RustDependencyPath,
};
use devmap_resolve::model::{ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

const DECOY_SRC: &str = r#"
pub struct Decoy;
pub struct Result;
pub struct Value;
impl Value {
    pub fn as_str(&self) {}
}
impl Decoy {
    pub fn from_str(_s: &str) {}
    pub fn tempdir() {}
    pub fn unwrap(&self) {}
    pub fn as_str(&self) {}
    pub fn custom_method(&self) {}
    pub fn missing_fn() {}
    pub fn unknown_fn() {}
    pub fn missing_own_fn() {}
}
"#;

fn resolve_with_manifests(
    files: &[(&str, &str)],
    rust_crates: Vec<RustCrateManifest>,
) -> ResolutionResult {
    let mut all_files: Vec<(&str, &str)> = files.to_vec();
    all_files.push(("crates/decoy/src/lib.rs", DECOY_SRC));
    let extractions: Vec<_> = all_files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&ProjectManifests {
        rust_crates,
        ..ProjectManifests::default()
    });
    resolver.index_extractions(&extractions);
    resolver.resolve_all(&extractions).unwrap()
}

fn unresolved_for_receiver<'a>(
    res: &'a ResolutionResult,
    file: &str,
    callee: &str,
    receiver: &str,
) -> Vec<&'a UnresolvedClass> {
    res.unresolved
        .iter()
        .filter(|row| {
            row.source_file == file
                && row.callee_name == callee
                && row.receiver.as_deref() == Some(receiver)
        })
        .map(|row| &row.class)
        .collect()
}

#[test]
fn direct_external_cargo_crate_calls_and_type_refs_without_use_classify_as_external() {
    let manifest = parse_cargo_manifest(
        "crates/app",
        r#"
[package]
name = "app"
version = "0.1.0"

[dependencies]
serde-json = "1.0"
anyhow = "1.0"
tempfile = "3.10"
"#,
    )
    .expect("valid Cargo.toml")
    .package
    .expect("package manifest");

    let src = r#"
pub fn parse(raw: &str) -> anyhow::Result<serde_json::Value> {
    let _dir = tempfile::tempdir();
    let val = serde_json::from_str(raw);
    Ok(val)
}

pub fn use_qualified_external_type(val: &serde_json::Value) {
    let _ = val.as_str();
}
"#;

    let res = resolve_with_manifests(&[("crates/app/src/lib.rs", src)], vec![manifest]);

    assert_eq!(
        unresolved_for_receiver(&res, "crates/app/src/lib.rs", "from_str", "serde_json"),
        vec![&UnresolvedClass::External {
            module: "serde_json".to_string(),
        }],
        "hyphenated Cargo dep `serde-json` should normalize to `serde_json` and classify as External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_for_receiver(&res, "crates/app/src/lib.rs", "tempdir", "tempfile"),
        vec![&UnresolvedClass::External {
            module: "tempfile".to_string(),
        }],
        "direct `tempfile::tempdir()` without `use` should classify as External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_for_receiver(&res, "crates/app/src/lib.rs", "Result", "anyhow"),
        vec![&UnresolvedClass::External {
            module: "anyhow".to_string(),
        }],
        "direct `anyhow::Result` type reference without `use` should classify as External(anyhow): {:?}",
        res.unresolved
    );
    let value_rows = unresolved_for_receiver(&res, "crates/app/src/lib.rs", "Value", "serde_json");
    assert!(
        !value_rows.is_empty()
            && value_rows.iter().all(|c| {
                matches!(
                    c,
                    UnresolvedClass::External { module } if module == "serde_json"
                )
            }),
        "direct `serde_json::Value` type reference without `use` should classify as External(serde_json): {:?}",
        res.unresolved
    );
    // `rust_receiver_is_external` inherits `external_module_roots` for direct qualified external types
    // so `val.as_str()` on `&serde_json::Value` must not spuriously bind `Decoy::as_str`.
    assert!(
        res.edges
            .iter()
            .all(|e| !(e.source_file == "crates/app/src/lib.rs"
                && e.target_symbol.ends_with(".as_str"))),
        "qualified external type receiver must not bind repo-local methods: {:?}",
        res.edges
    );
}

#[test]
fn renamed_cargo_dep_uses_code_alias_and_excludes_workspace_members_and_unresolved_inherited() {
    let app_manifest = parse_cargo_manifest(
        "crates/app",
        r#"
[package]
name = "app"
version = "0.1.0"

[dependencies]
json-alias = { package = "serde-json", version = "1.0" }
ws-member = { path = "../ws_member" }
ws-renamed = { package = "ws_member", path = "../ws_member" }
mystery-ws = { workspace = true }
"#,
    )
    .expect("valid Cargo.toml")
    .package
    .expect("package manifest");

    let ws_member_manifest = RustCrateManifest {
        dir: "crates/ws_member".to_string(),
        names: vec!["ws_member".to_string()],
        ..RustCrateManifest::default()
    };

    let app_src = r#"
pub fn run(raw: &str) {
    let _ = json_alias::from_str(raw);
    let _ = serde_json::from_str(raw);
    let _ = ws_member::missing_fn();
    let _ = ws_renamed::missing_fn();
    let _ = mystery_ws::unknown_fn();
    let _ = app::missing_own_fn();
}
"#;
    let ws_member_src = r#"
pub fn existing() {}
"#;

    let res = resolve_with_manifests(
        &[
            ("crates/app/src/lib.rs", app_src),
            ("crates/ws_member/src/lib.rs", ws_member_src),
        ],
        vec![app_manifest, ws_member_manifest],
    );

    // Code-spelled alias `json_alias` (from `json-alias = { package = "serde-json" }`) is External.
    assert_eq!(
        unresolved_for_receiver(&res, "crates/app/src/lib.rs", "from_str", "json_alias"),
        vec![&UnresolvedClass::External {
            module: "json_alias".to_string(),
        }],
        "renamed external dep should seed code-spelled alias `json_alias`: {:?}",
        res.unresolved
    );

    // Original package name `serde_json` is NOT seeded when renamed to `json-alias`.
    assert_eq!(
        unresolved_for_receiver(&res, "crates/app/src/lib.rs", "from_str", "serde_json"),
        vec![&UnresolvedClass::UninferredReceiver],
        "original package name must not be seeded when renamed: {:?}",
        res.unresolved
    );

    // Workspace members (`ws_member`, `ws_renamed`), `unresolved_inherited` (`mystery_ws`),
    // and the owning package's own library name (`app`) must NOT be classified as External.
    for (recv, callee) in [
        ("ws_member", "missing_fn"),
        ("ws_renamed", "missing_fn"),
        ("mystery_ws", "unknown_fn"),
        ("app", "missing_own_fn"),
    ] {
        let classes = unresolved_for_receiver(&res, "crates/app/src/lib.rs", callee, recv);
        assert!(
            !classes.is_empty(),
            "expected unresolved row for `{recv}::{callee}`: {:?}",
            res.unresolved
        );
        for class in classes {
            assert!(
                !matches!(class, UnresolvedClass::External { .. }),
                "`{recv}::{callee}` must NOT be classified as External: {class:?}"
            );
        }
    }
}

#[test]
fn shadowed_local_binding_and_package_boundaries_and_chained_calls_are_preserved() {
    let crate_a_manifest = RustCrateManifest {
        dir: "crates/a".to_string(),
        names: vec!["a".to_string()],
        dependencies: vec![
            RustDependency {
                name: "bytes".to_string(),
                package: None,
                unresolved_inherited: false,
                path: None,
            },
            RustDependency {
                name: "tempfile".to_string(),
                package: None,
                unresolved_inherited: false,
                path: None,
            },
            RustDependency {
                name: "local_only".to_string(),
                package: None,
                unresolved_inherited: false,
                path: Some(RustDependencyPath {
                    base: "crates/a".to_string(),
                    path: "../local_only".to_string(),
                    inherited: false,
                }),
            },
        ],
        ..RustCrateManifest::default()
    };
    let crate_b_manifest = RustCrateManifest {
        dir: "crates/b".to_string(),
        names: vec!["b".to_string()],
        dependencies: vec![],
        ..RustCrateManifest::default()
    };

    let crate_a_src = r#"
pub fn shadowed_local() {
    let bytes = get_unknown();
    let _ = bytes.custom_method();
}

pub fn chained_calls() {
    let _ = tempfile::tempdir().unwrap();
    let _ = std::fs::write("a", "b").unwrap();
}
"#;
    let crate_b_src = r#"
pub fn unrelated_crate() {
    let _ = tempfile::tempdir();
}
"#;

    let res = resolve_with_manifests(
        &[
            ("crates/a/src/lib.rs", crate_a_src),
            ("crates/b/src/lib.rs", crate_b_src),
        ],
        vec![crate_a_manifest, crate_b_manifest],
    );

    // Shadowed local variable `bytes` must NOT be classified as External.
    let shadowed_classes =
        unresolved_for_receiver(&res, "crates/a/src/lib.rs", "custom_method", "bytes");
    assert_eq!(
        shadowed_classes,
        vec![&UnresolvedClass::UninferredReceiver],
        "shadowed local binding `bytes` must remain UninferredReceiver, not External: {:?}",
        res.unresolved
    );

    // Chained calls (`tempfile::tempdir().unwrap()` and `std::fs::write("a", "b").unwrap()`)
    // must remain outside direct bare-module externalization (must NOT be External).
    let unwrap_rows: Vec<_> = res
        .unresolved
        .iter()
        .filter(|r| r.source_file == "crates/a/src/lib.rs" && r.callee_name == "unwrap")
        .collect();
    assert_eq!(
        unwrap_rows.len(),
        2,
        "expected 2 unresolved `unwrap` rows for chained calls: {:?}",
        res.unresolved
    );
    for row in unwrap_rows {
        assert_eq!(
            row.class,
            UnresolvedClass::UninferredReceiver,
            "chained call `.unwrap()` must remain UninferredReceiver, not External: {row:?}"
        );
    }

    // Package boundary isolation: `crates/b` does not declare `tempfile`, so `crates/a`'s
    // dependency must NOT leak into `crates/b`.
    let crate_b_rows = unresolved_for_receiver(&res, "crates/b/src/lib.rs", "tempdir", "tempfile");
    assert_eq!(
        crate_b_rows,
        vec![&UnresolvedClass::UninferredReceiver],
        "crate A's external dependencies must not leak across package boundaries into crate B: {:?}",
        res.unresolved
    );
}
