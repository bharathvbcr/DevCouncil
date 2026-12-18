//! Integration tests for seeding per-package external Cargo crate roots into
//! `external_module_roots` and classifying guarded chained external-crate calls
//! without file-level `use` statements.

use devmap_extract::{extract_file, ProjectManifests, RustCrateManifest, RustDependency};
use devmap_resolve::model::{ResolutionResult, UnresolvedClass};
use devmap_resolve::Resolver;

fn resolve_with_manifests(
    files: &[(&str, &str)],
    rust_crates: Vec<RustCrateManifest>,
) -> ResolutionResult {
    let extractions: Vec<_> = files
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

fn unresolved_classes<'a>(
    res: &'a ResolutionResult,
    callee: &str,
    receiver_substr: &str,
) -> Vec<&'a UnresolvedClass> {
    res.unresolved
        .iter()
        .filter(|row| {
            row.callee_name == callee
                && row
                    .receiver
                    .as_deref()
                    .is_some_and(|r| r.contains(receiver_substr))
        })
        .map(|row| &row.class)
        .collect()
}

fn ext_dep(name: &str) -> RustDependency {
    RustDependency {
        name: name.to_string(),
        package: None,
        unresolved_inherited: false,
        path: None,
    }
}

#[test]
fn direct_external_cargo_crate_paths_classify_without_use() {
    let manifests = vec![RustCrateManifest {
        dir: "crates/app".to_string(),
        names: vec!["app".to_string()],
        dependencies: vec![
            ext_dep("serde_json"),
            ext_dep("rusqlite"),
            ext_dep("anyhow"),
        ],
        ..RustCrateManifest::default()
    }];

    // Declare local symbols with colliding names so unresolved calls would
    // otherwise fall into UninferredReceiver instead of NoNamesake.
    let src = r#"
pub struct Decoy;
impl Decoy {
    pub fn from_str(_s: &str) {}
    pub fn open(_p: &str) {}
    pub fn execute(&self, _sql: &str) {}
}

pub fn run(raw: &str, path: &str, conn: &rusqlite::Connection) -> anyhow::Result<()> {
    let _ = serde_json::from_str(raw);
    let _ = rusqlite::Connection::open(path);
    conn.execute("SELECT 1");
    Ok(())
}
"#;

    let res = resolve_with_manifests(&[("crates/app/src/lib.rs", src)], manifests);

    assert_eq!(
        unresolved_classes(&res, "from_str", "serde_json"),
        vec![&UnresolvedClass::External {
            module: "serde_json".to_string()
        }],
        "direct serde_json::from_str without use should be External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "open", "rusqlite::Connection"),
        vec![&UnresolvedClass::External {
            module: "rusqlite".to_string()
        }],
        "direct rusqlite::Connection::open without use should be External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "execute", "conn"),
        vec![&UnresolvedClass::External {
            module: "rusqlite".to_string()
        }],
        "direct qualified &rusqlite::Connection parameter receiver without use should be External: {:?}",
        res.unresolved
    );
}

#[test]
fn guarded_chained_external_crate_calls_classify_without_use() {
    let manifests = vec![RustCrateManifest {
        dir: "crates/app".to_string(),
        names: vec!["app".to_string()],
        dependencies: vec![ext_dep("tempfile"), ext_dep("rusqlite")],
        ..RustCrateManifest::default()
    }];

    // Free functions named `unwrap` and `expect` exist in the Rust corpus so
    // `family_declares` is true (preventing NoNamesake), while NO repo-local
    // trait or impl declares `unwrap` or `expect` in `type_methods`.
    let src = r#"
pub fn unwrap() {}
pub fn expect() {}

pub fn drive(path: &str) {
    let _ = tempfile::tempdir().unwrap();
    let _ = rusqlite::Connection::open(path).expect("open");
}
"#;

    let res = resolve_with_manifests(&[("crates/app/src/lib.rs", src)], manifests);

    assert_eq!(
        unresolved_classes(&res, "unwrap", "tempfile"),
        vec![&UnresolvedClass::External {
            module: "tempfile".to_string()
        }],
        "guarded tempfile::tempdir().unwrap() chain should classify as External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "expect", "rusqlite"),
        vec![&UnresolvedClass::External {
            module: "rusqlite".to_string()
        }],
        "guarded rusqlite::Connection::open(path).expect() chain should classify as External: {:?}",
        res.unresolved
    );
}

#[test]
fn std_core_alloc_chained_receivers_are_never_externalized() {
    let manifests = vec![RustCrateManifest {
        dir: "crates/app".to_string(),
        names: vec!["app".to_string()],
        dependencies: vec![ext_dep("tempfile")],
        ..RustCrateManifest::default()
    }];

    // Free function `unwrap` keeps the unresolved rows in UninferredReceiver
    // rather than NoNamesake.
    let src = r#"
pub fn unwrap() {}

pub fn drive() {
    let _ = std::fs::write("out.txt", "body").unwrap();
    let _ = core::str::from_utf8(b"hi").unwrap();
    let _ = alloc::string::String::from_utf8(vec![]).unwrap();
}
"#;

    let res = resolve_with_manifests(&[("crates/app/src/lib.rs", src)], manifests);

    assert_eq!(
        unresolved_classes(&res, "unwrap", "std::fs"),
        vec![&UnresolvedClass::UninferredReceiver],
        "std:: chained receiver must stay UninferredReceiver: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "unwrap", "core::str"),
        vec![&UnresolvedClass::UninferredReceiver],
        "core:: chained receiver must stay UninferredReceiver: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "unwrap", "alloc::string"),
        vec![&UnresolvedClass::UninferredReceiver],
        "alloc:: chained receiver must stay UninferredReceiver: {:?}",
        res.unresolved
    );
}

#[test]
fn chained_external_call_abstains_when_repo_local_extension_trait_declares_callee() {
    let manifests = vec![RustCrateManifest {
        dir: "crates/app".to_string(),
        names: vec!["app".to_string()],
        dependencies: vec![ext_dep("tempfile"), ext_dep("rusqlite")],
        ..RustCrateManifest::default()
    }];

    let src = r#"
pub trait TempDirExt {
    fn clean_join(&self, name: &str) -> String;
}

impl TempDirExt for String {
    fn clean_join(&self, name: &str) -> String {
        format!("{self}/{name}")
    }
}

pub fn drive() {
    let _ = tempfile::tempdir().clean_join("a");
}
"#;

    let res = resolve_with_manifests(&[("crates/app/src/lib.rs", src)], manifests);

    assert_eq!(
        unresolved_classes(&res, "clean_join", "tempfile"),
        vec![&UnresolvedClass::UninferredReceiver],
        "chained external call targeting a repo-local extension trait method must stay UninferredReceiver: {:?}",
        res.unresolved
    );
}

#[test]
fn chained_external_call_abstains_across_closure_combinator() {
    let manifests = vec![RustCrateManifest {
        dir: "crates/app".to_string(),
        names: vec!["app".to_string()],
        dependencies: vec![ext_dep("serde_json")],
        ..RustCrateManifest::default()
    }];

    let src = r#"
pub fn finish() {}
pub struct Local;
impl Local {
    pub fn new() -> Self { Local }
}

pub fn drive(raw: &str) {
    let _ = serde_json::from_str(raw).map(|_| Local::new()).finish();
}
"#;

    let res = resolve_with_manifests(&[("crates/app/src/lib.rs", src)], manifests);

    assert_eq!(
        unresolved_classes(&res, "finish", "serde_json"),
        vec![&UnresolvedClass::UninferredReceiver],
        "chain crossing a closure combinator (.map) must stay UninferredReceiver: {:?}",
        res.unresolved
    );
}

#[test]
fn manifest_normalization_renames_workspace_exclusions_and_shadowing() {
    let root = std::env::temp_dir().join(format!(
        "devmap-rust-cargo-ext-roots-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("crates/local_member/src")).unwrap();
    std::fs::create_dir_all(root.join("crates/app/src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        r#"
[workspace]
members = ["crates/local_member", "crates/app"]
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("crates/local_member/Cargo.toml"),
        r#"
[package]
name = "local-member"
version = "0.1.0"
"#,
    )
    .unwrap();
    std::fs::write(
        root.join("crates/app/Cargo.toml"),
        r#"
[package]
name = "app-pkg"
version = "0.1.0"

[dependencies]
serde-json = "1"
my-alias = { package = "actual-ext-crate", version = "1" }
local-member = { path = "../local_member" }
missing-ws = { workspace = true }
"#,
    )
    .unwrap();

    let manifests = devmap_extract::gomod::collect_project_manifests(&root).unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        !manifests.rust_crates.is_empty(),
        "expected Cargo manifests to be discovered"
    );

    let local_member_src = "pub fn ping() {}\n";
    let app_src = r#"
pub struct Decoy;
impl Decoy {
    pub fn from_str(_s: &str) {}
    pub fn call_ext(&self) {}
    pub fn missing_fn(&self) {}
    pub fn own_fn(&self) {}
    pub fn shadowed(&self) {}
}

pub fn drive(raw: &str) {
    // Normalized hyphen -> underscore (`serde-json` -> `serde_json`).
    let _ = serde_json::from_str(raw);
    // Renamed package (`my-alias = { package = "actual-ext-crate" }` -> `my_alias`).
    let _ = my_alias::Client::call_ext();
    // Unresolved inherited workspace dependency (`missing-ws = { workspace = true }`) must NOT be seeded.
    let _ = missing_ws::Client::missing_fn();
    // Workspace member (`local-member`) must NOT be seeded as External.
    let _ = local_member::missing::missing_fn();
    // Crate's own library name (`app_pkg`) must NOT be seeded as External.
    let _ = app_pkg::missing::own_fn();
}

pub fn drive_shadowed() {
    // Shadowed local binding (`let serde_json = ...`) must veto External.
    let serde_json = Decoy;
    serde_json.shadowed();
}
"#;

    let extractions = vec![
        extract_file("crates/local_member/src/lib.rs", local_member_src),
        extract_file("crates/app/src/lib.rs", app_src),
    ];
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let res = resolver.resolve_all(&extractions).unwrap();

    assert_eq!(
        unresolved_classes(&res, "from_str", "serde_json"),
        vec![&UnresolvedClass::External {
            module: "serde_json".to_string()
        }],
        "hyphen-normalized serde_json should be External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "call_ext", "my_alias"),
        vec![&UnresolvedClass::External {
            module: "my_alias".to_string()
        }],
        "package-renamed my_alias should be External: {:?}",
        res.unresolved
    );
    assert_eq!(
        unresolved_classes(&res, "missing_fn", "missing_ws"),
        vec![&UnresolvedClass::UninferredReceiver],
        "unresolved_inherited dependency must NOT be seeded as External: {:?}",
        res.unresolved
    );
    assert!(
        !unresolved_classes(&res, "missing_fn", "local_member")
            .iter()
            .any(|c| matches!(c, UnresolvedClass::External { .. })),
        "workspace member must NOT be classified as External: {:?}",
        res.unresolved
    );
    assert!(
        !unresolved_classes(&res, "own_fn", "app_pkg")
            .iter()
            .any(|c| matches!(c, UnresolvedClass::External { .. })),
        "crate's own library name must NOT be classified as External: {:?}",
        res.unresolved
    );
    assert!(
        !unresolved_classes(&res, "shadowed", "serde_json")
            .iter()
            .any(|c| matches!(c, UnresolvedClass::External { .. })),
        "shadowed local binding named serde_json must NOT be classified as External: {:?}",
        res.unresolved
    );
}
