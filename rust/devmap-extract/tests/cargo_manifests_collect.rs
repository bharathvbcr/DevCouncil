//! The manifest pass reads what each `Cargo.toml` says its crate is — names,
//! `[lib] path`, `[[bin]] path`, `[workspace] members` — and a manifest it
//! cannot read, or one naming a path that is not there, is a recorded gap.
//!
//! Before this, `parse_cargo_crate_names` answered `None` for a virtual
//! workspace and for invalid TOML alike, and the collector dropped both with
//! no row: a broken `Cargo.toml` took its crate's name with it and every
//! `use <name>::…` was filed `External` with nothing saying why.

use std::path::{Path, PathBuf};

use devmap_extract::collect_project_manifests;
use devmap_extract::gomod::{parse_cargo_manifest, CargoManifest};
use devmap_extract::model::DiscoverySkipReason;
use devmap_extract::{owning_rust_crate, RustCrateManifest, RustDependencyPath};

fn reason_text(reason: &DiscoverySkipReason) -> String {
    match reason {
        DiscoverySkipReason::Unreadable { reason } => reason.clone(),
        other => format!("{other:?}"),
    }
}

fn scratch(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-cargo-manifests-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root.canonicalize().unwrap()
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, contents).unwrap();
}

fn refusal_for(refusals: &[(String, DiscoverySkipReason)], path: &str) -> Option<String> {
    refusals
        .iter()
        .find(|(refused, _)| refused == path)
        .map(|(_, reason)| reason_text(reason))
}

#[test]
fn target_paths_and_names_are_read_relative_to_the_manifest() {
    let parsed = parse_cargo_manifest(
        "crates/engine",
        "[package]\nname = \"engine-core\"\n\n[lib]\nname = \"ecore\"\npath = \"lib/core.rs\"\n\n\
         [[bin]]\nname = \"cli\"\npath = \"../tools/./cli/entry.rs\"\n\n[[bin]]\nname = \"auto\"\n",
    )
    .unwrap();
    assert_eq!(
        parsed,
        CargoManifest {
            package: Some(RustCrateManifest {
                dir: "crates/engine".to_string(),
                names: vec!["ecore".to_string(), "engine_core".to_string()],
                lib_path: Some("crates/engine/lib/core.rs".to_string()),
                bin_paths: vec!["crates/tools/cli/entry.rs".to_string()],
                dependencies: Vec::new(),
            }),
            workspace_members: Vec::new(),
            workspace_dependencies: Vec::new(),
        }
    );
}

/// A dependency is spelled by its key and is the package its `package` key
/// names; `workspace = true` takes the package from the nearest workspace table,
/// and stays unresolved when none has the name.
#[test]
fn dependency_names_are_told_apart_from_the_packages_they_stand_for() {
    let parsed = parse_cargo_manifest(
        "app",
        "[package]\nname = \"app\"\n\n[dependencies]\nserde = \"1\"\n\
         log = { package = \"dep-crate\", path = \"../dep\" }\n\
         anyhow = { workspace = true }\n\n\
         [dev-dependencies]\ntracing = { version = \"0.1\" }\n\n\
         [target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
    )
    .unwrap();
    let dependencies = parsed.package.unwrap().dependencies;
    let by_name = |name: &str| {
        dependencies
            .iter()
            .find(|dependency| dependency.name == name)
    };
    assert_eq!(by_name("serde").unwrap().package_name(), Some("serde"));
    assert_eq!(by_name("log").unwrap().package_name(), Some("dep_crate"));
    assert_eq!(by_name("tracing").unwrap().package_name(), Some("tracing"));
    assert_eq!(by_name("libc").unwrap().package_name(), Some("libc"));
    assert_eq!(by_name("anyhow").unwrap().package_name(), None);

    let workspace = parse_cargo_manifest(
        "",
        "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\n\
         anyhow = { package = \"renamed\", version = \"1\" }\n",
    )
    .unwrap();
    assert_eq!(workspace.workspace_dependencies.len(), 1);
    assert_eq!(
        workspace.workspace_dependencies[0].package_name(),
        Some("renamed")
    );
}

/// A refusal is stored, so it names the line that is not TOML and does not
/// quote it.
#[test]
fn a_parse_refusal_does_not_quote_the_manifest() {
    let source = "[package]\nname = \"x\"\ntoken = zebra-moon-417 oops\n";
    for reason in [
        parse_cargo_manifest("", source).unwrap_err(),
        devmap_extract::pyproject::parse_pyproject_roots("", source).unwrap_err(),
    ] {
        assert!(
            reason.contains("could not be parsed as TOML at line 3"),
            "{reason}"
        );
        assert!(!reason.contains("zebra"), "{reason}");
    }
}

/// A virtual workspace names no crate and is not an error; invalid TOML is.
/// The two used to be one `None`.
#[test]
fn a_virtual_workspace_is_not_a_parse_failure() {
    let virtual_workspace =
        parse_cargo_manifest("", "[workspace]\nmembers = [\"a\", \"crates/*\"]\n").unwrap();
    assert_eq!(virtual_workspace.package, None);
    assert_eq!(virtual_workspace.workspace_members, vec!["a", "crates/*"]);

    for (source, expected) in [
        ("[package\nname = \"x\"\n", "could not be parsed as TOML"),
        (
            "[dependencies]\nserde = \"1\"\n",
            "neither a `[package]` nor a `[workspace]`",
        ),
        (
            "[package]\nversion = \"0.1.0\"\n",
            "`[package]` has no `name`",
        ),
        (
            "[package]\nname = \"x\"\n[lib]\npath = 7\n",
            "`lib.path` is not a string",
        ),
        (
            "[package]\nname = \"x\"\n[lib]\npath = \"../../out.rs\"\n",
            "leaves the repository",
        ),
        (
            "[package]\nname = \"x\"\n[[bin]]\npath = [\"a\"]\n",
            "`bin.path` is not a string",
        ),
        (
            "[workspace]\nmembers = \"a\"\n",
            "`workspace.members` is not an array",
        ),
    ] {
        let error = parse_cargo_manifest("pkg", source).unwrap_err();
        assert!(error.contains(expected), "{source:?}: {error}");
    }
}

/// `name = { workspace = true }` takes its package from the workspace table the
/// walk found; with no table that has the name it stays unknown.
#[test]
fn an_inherited_dependency_takes_its_package_from_the_workspace_table() {
    let root = scratch("inherited");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\nlog = { package = \"dep\", path = \"dep\" }\n",
    );
    write(
        &root,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nlog = { workspace = true }\nlost = { workspace = true }\n",
    );
    write(&root, "app/src/lib.rs", "pub fn f() {}\n");
    let manifests = collect_project_manifests(&root).unwrap();
    let app = manifests
        .rust_crates
        .iter()
        .find(|krate| krate.dir == "app")
        .unwrap();
    let package_of = |name: &str| {
        app.dependencies
            .iter()
            .find(|dependency| dependency.name == name)
            .unwrap()
            .package_name()
    };
    assert_eq!(package_of("log"), Some("dep"));
    assert_eq!(package_of("lost"), None);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_unparseable_cargo_toml_is_a_recorded_gap_not_silence() {
    let root = scratch("unparseable");
    write(&root, "broken/Cargo.toml", "[package\nname = \"broken\"\n");
    write(&root, "broken/src/lib.rs", "pub fn f() {}\n");
    write(&root, "virtual/Cargo.toml", "[workspace]\nmembers = []\n");
    write(&root, "good/Cargo.toml", "[package]\nname = \"good-one\"\n");
    write(&root, "good/src/lib.rs", "pub fn g() {}\n");

    let manifests = collect_project_manifests(&root).unwrap();
    let reason = refusal_for(&manifests.refusals, "broken/Cargo.toml")
        .expect("an unparseable Cargo.toml must be a refusal row");
    assert!(
        reason.contains("could not be read as a Cargo manifest")
            && reason.contains("could not be parsed as TOML"),
        "{reason}"
    );
    assert_eq!(
        refusal_for(&manifests.refusals, "virtual/Cargo.toml"),
        None,
        "a virtual workspace is a manifest read cleanly"
    );
    assert!(manifests.examined.contains("virtual/Cargo.toml"));
    let dirs: Vec<&str> = manifests
        .rust_crates
        .iter()
        .map(|krate| krate.dir.as_str())
        .collect();
    assert_eq!(dirs, vec!["good"]);
    assert_eq!(manifests.rust_crates[0].names, vec!["good_one"]);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn declared_paths_that_do_not_exist_are_recorded_and_the_rest_is_kept() {
    let root = scratch("missing");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"engine\", \"gone\", \"crates/*\", \"nowhere/*\"]\n",
    );
    write(
        &root,
        "engine/Cargo.toml",
        "[package]\nname = \"engine\"\n[lib]\npath = \"lib/core.rs\"\n\
         [[bin]]\nname = \"a\"\npath = \"cli/a.rs\"\n[[bin]]\nname = \"b\"\npath = \"cli/b.rs\"\n",
    );
    write(&root, "engine/lib/core.rs", "pub fn run() {}\n");
    write(&root, "engine/cli/a.rs", "fn main() {}\n");
    write(
        &root,
        "crates/one/Cargo.toml",
        "[package]\nname = \"one\"\n",
    );

    let manifests = collect_project_manifests(&root).unwrap();
    let workspace =
        refusal_for(&manifests.refusals, "Cargo.toml").expect("members with no manifest are a gap");
    assert!(workspace.contains("member `gone`"), "{workspace}");
    assert!(workspace.contains("member `nowhere/*`"), "{workspace}");
    assert!(!workspace.contains("member `engine`"), "{workspace}");
    assert!(!workspace.contains("member `crates/*`"), "{workspace}");

    let engine = refusal_for(&manifests.refusals, "engine/Cargo.toml")
        .expect("a target path that is not a file is a gap");
    assert!(engine.contains("target `engine/cli/b.rs`"), "{engine}");
    assert!(!engine.contains("core.rs"), "{engine}");

    let engine_crate = manifests
        .rust_crates
        .iter()
        .find(|krate| krate.dir == "engine")
        .expect("the package is still read");
    assert_eq!(engine_crate.lib_path.as_deref(), Some("engine/lib/core.rs"));
    assert_eq!(
        engine_crate.bin_paths,
        vec!["engine/cli/a.rs".to_string(), "engine/cli/b.rs".to_string()]
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A `path` dependency is recorded with the manifest Cargo anchors it at: the
/// member's own for a direct entry, the workspace root's for one inherited
/// through `workspace = true`. Anchored at the member, `../gus` from
/// `[workspace.dependencies]` would name `app/../gus` — a sibling of the
/// member — instead of the checkout beside the workspace.
#[test]
fn a_path_dependency_is_anchored_where_cargo_anchors_it() {
    let root = scratch("path-deps");
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\n\
         gus = { package = \"gusset\", path = \"../gus/crates/gusset\" }\nserde = \"1\"\n",
    );
    write(
        &root,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\ngus = { workspace = true }\n\
         serde = { workspace = true }\nlocal = { path = \"../vendor/local\" }\n",
    );
    write(&root, "app/src/main.rs", "fn main() {}\n");
    let manifests = collect_project_manifests(&root).unwrap();
    let app = manifests
        .rust_crates
        .iter()
        .find(|krate| krate.dir == "app")
        .expect("app crate read");
    let by_name = |name: &str| {
        app.dependencies
            .iter()
            .find(|dependency| dependency.name == name)
            .unwrap_or_else(|| panic!("{name} missing: {:?}", app.dependencies))
    };
    assert_eq!(
        by_name("gus").path,
        Some(RustDependencyPath {
            base: String::new(),
            path: "../gus/crates/gusset".to_string(),
            inherited: true,
        })
    );
    assert_eq!(by_name("gus").package_name(), Some("gusset"));
    assert_eq!(
        by_name("local").path,
        Some(RustDependencyPath {
            base: "app".to_string(),
            path: "../vendor/local".to_string(),
            inherited: false,
        })
    );
    assert_eq!(
        by_name("serde").path,
        None,
        "a registry dependency has no path"
    );

    // Membership is the nearest manifest above the file.
    assert_eq!(
        owning_rust_crate(&manifests.rust_crates, "app/src/main.rs")
            .map(|krate| krate.dir.as_str()),
        Some("app")
    );
    assert!(owning_rust_crate(&manifests.rust_crates, "application/src/x.rs").is_none());
    let _ = std::fs::remove_dir_all(&root);
}
