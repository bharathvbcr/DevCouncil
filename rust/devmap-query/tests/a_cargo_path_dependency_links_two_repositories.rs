//! A Rust crate in one repository that depends on a crate in another by
//! `path = ".."` is a cross-repository link, and `devmap workspace links` and
//! `devmap federate impact` both report it.
//!
//! Measured 2026-11-28 over the 21-repository registry: 22 Cargo `path`
//! dependencies cross a repository root (Lappi-decision → ojas and tessl, ojas
//! ↔ tessl, DevCouncil and ojas → gusset), and `workspace links` reported none
//! of them, because the provider side knew Go modules and Python packages
//! only. `federate impact` matched a root `Cargo.toml` `[package] name`
//! instead, which misses every crate below the root and would claim a
//! crates.io dependency for any registered repository that happens to share
//! its name.
//!
//! The evidence here is the one Cargo itself resolves by: the dependency's
//! `path`, anchored at the manifest that declares it. A crate *name* is never
//! enough — the consumer below builds an in-repo library also called
//! `gusset`, exactly as DevCouncil's `rust/gusset-engine` does, and a registered
//! repository publishes a crate named `serde`.

use std::path::{Path, PathBuf};

use devmap_query::workspace::{LinkKind, Workspace};
use devmap_query::{federate_impact, link_candidates, FederatedHitKind, OpenedWorkspace};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

/// Pid, time *and* a counter: the tests here run on parallel threads of one
/// process, and macOS's clock is coarse enough for two to read the same time.
/// They shared one fixture directory that way, and the invalid `package.json`
/// one test writes surfaced as a gap in the other.
static SEQUENCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn scratch(tag: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "devmap-rust-path-links-{tag}-{seq}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

fn index(repo: &Path) {
    let db = devmap_extract::paths::store_path(repo);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let extractions = devmap_extract::extract_tree(repo).unwrap();
    let resolution = Resolver::new().resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo.display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
}

/// Four repositories under one directory:
///
/// - `gus`: a virtual workspace whose member `crates/gusset` is the package
///   `gusset` — no root `[package]` to match a name against.
/// - `dc`: `rust/engine` takes `gusset` by path under the local name
///   `gusset_core`, and is itself built as `[lib] name = "gusset"`;
///   `rust/other` has no dependency on it and spells `gusset::`, which is
///   the in-repo library and nothing else.
/// - `ws`: the member `app` inherits `gusset` from `[workspace.dependencies]`,
///   whose `path` is relative to the workspace root, not to `app/`.
/// - `serde_repo`: publishes a crate named `serde`, which `dc` depends on from
///   crates.io.
fn fixture() -> PathBuf {
    let root = scratch("fixture");
    let gus = root.join("gus");
    write(
        &gus,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/gusset\", \"crates/gx\"]\n",
    );
    // A package whose library is named differently: code that depends on it
    // without renaming it spells the `[lib] name`, not the dependency key.
    write(
        &gus,
        "crates/gx/Cargo.toml",
        "[package]\nname = \"gx-pkg\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"gx_lib\"\n",
    );
    write(&gus, "crates/gx/src/lib.rs", "pub fn gx() {}\n");
    write(
        &gus,
        "crates/gusset/Cargo.toml",
        "[package]\nname = \"gusset\"\nversion = \"0.1.0\"\n",
    );
    write(
        &gus,
        "crates/gusset/src/lib.rs",
        "pub fn register_engine() {}\n",
    );

    let dc = root.join("dc");
    write(
        &dc,
        "rust/engine/Cargo.toml",
        "[package]\nname = \"dc-engine\"\nversion = \"0.1.0\"\n\n[lib]\nname = \"gusset\"\n\n[dependencies]\ngusset_core = { package = \"gusset\", path = \"../../../gus/crates/gusset\" }\nserde = \"1\"\n",
    );
    write(
        &dc,
        "rust/engine/src/lib.rs",
        "use gusset_core::register_engine;\nuse serde::Serialize;\n\npub fn run() {\n    register_engine();\n}\n",
    );
    write(
        &dc,
        "rust/other/Cargo.toml",
        "[package]\nname = \"dc-other\"\nversion = \"0.1.0\"\n",
    );
    write(
        &dc,
        "rust/other/src/lib.rs",
        "use gusset::run;\n\npub fn again() {\n    run();\n}\n",
    );

    write(
        &dc,
        "rust/third/Cargo.toml",
        "[package]\nname = \"dc-third\"\nversion = \"0.1.0\"\n\n[dependencies]\ngx-pkg = { path = \"../../../gus/crates/gx\" }\n",
    );
    write(
        &dc,
        "rust/third/src/lib.rs",
        "use gx_lib::gx;\n\npub fn third() {\n    gx();\n}\n",
    );

    let ws = root.join("ws");
    write(
        &ws,
        "Cargo.toml",
        "[workspace]\nmembers = [\"app\"]\n\n[workspace.dependencies]\ngusset = { path = \"../gus/crates/gusset\" }\n",
    );
    write(
        &ws,
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\ngusset = { workspace = true }\n",
    );
    write(
        &ws,
        "app/src/main.rs",
        "use gusset::register_engine;\n\nfn main() {\n    register_engine();\n}\n",
    );

    let serde_repo = root.join("serde_repo");
    write(
        &serde_repo,
        "Cargo.toml",
        "[package]\nname = \"serde\"\nversion = \"1.0.0\"\n",
    );
    write(&serde_repo, "src/lib.rs", "pub trait Serialize {}\n");

    for repo in [&gus, &dc, &ws, &serde_repo] {
        index(repo);
    }
    root
}

fn workspace(root: &Path) -> Workspace {
    let mut workspace = Workspace::default();
    for name in ["gus", "dc", "ws", "serde_repo"] {
        let repo = root.join(name).canonicalize().unwrap();
        workspace.add(name.to_string(), repo).unwrap();
    }
    workspace
}

#[test]
fn a_cargo_path_dependency_into_another_repository_is_a_link_and_a_crate_name_is_not() {
    let root = fixture();
    let links = link_candidates(&OpenedWorkspace::from_registry(
        &workspace(&root),
        devmap_query::Freshness::GenerationOnly,
    ))
    .unwrap();
    assert!(
        links.coverage_gaps.is_empty(),
        "unexpected gaps: {:?}",
        links.coverage_gaps
    );
    let imports: Vec<_> = links
        .links
        .iter()
        .filter(|link| link.kind == LinkKind::Import)
        .collect();

    // The renamed path dependency: `gusset_core` is what the code spells, and
    // the evidence names the manifest line that says where it lives.
    let renamed = imports
        .iter()
        .find(|link| link.from_repo == "dc" && link.from_file == "rust/engine/src/lib.rs")
        .unwrap_or_else(|| panic!("no link from dc's engine: {imports:#?}"));
    assert_eq!(renamed.to_repo, "gus");
    assert_eq!(renamed.module_specifier, "gusset_core");
    assert!(
        renamed.evidence.contains("rust/engine/Cargo.toml")
            && renamed.evidence.contains("../../../gus/crates/gusset"),
        "evidence does not name the declaring manifest and path: {}",
        renamed.evidence
    );

    // Inherited from `[workspace.dependencies]`: the path is anchored at the
    // workspace root, where `../gus` reaches the sibling. Anchored at `app/`
    // it would name `ws/gus`, which does not exist.
    let inherited = imports
        .iter()
        .find(|link| link.from_repo == "ws" && link.from_file == "app/src/main.rs")
        .unwrap_or_else(|| panic!("no link from ws's app: {imports:#?}"));
    assert_eq!(inherited.to_repo, "gus");
    assert!(
        inherited.evidence.contains("workspace.dependencies"),
        "evidence does not say the path was inherited: {}",
        inherited.evidence
    );

    // Names alone never link: `use gusset::run` in a crate with no such
    // dependency is the in-repo library, and `serde` from crates.io is not the
    // registered repository that happens to publish a crate of that name.
    assert!(
        !imports
            .iter()
            .any(|link| link.from_repo == "dc" && link.from_file == "rust/other/src/lib.rs"),
        "a crate name with no path dependency was linked: {imports:#?}"
    );
    assert!(
        !imports.iter().any(|link| link.to_repo == "serde_repo"),
        "a crates.io dependency was linked to a namesake repository: {imports:#?}"
    );
    // Spelled by the target's `[lib] name`: Cargo exposes `gx-pkg` as
    // `gx_lib`, so that is what the code writes.
    let lib_named = imports
        .iter()
        .find(|link| link.from_repo == "dc" && link.from_file == "rust/third/src/lib.rs")
        .unwrap_or_else(|| panic!("no link from dc's third crate: {imports:#?}"));
    assert_eq!(lib_named.to_repo, "gus");
    assert_eq!(lib_named.module_specifier, "gx_lib");

    assert_eq!(
        imports.len(),
        3,
        "exactly the three path-dependency imports: {imports:#?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn federate_impact_proves_a_rust_caller_through_its_path_dependency() {
    let root = fixture();
    let manifest = root.join("workspace.json");
    let repos: Vec<_> = ["gus", "dc", "ws", "serde_repo"]
        .iter()
        .map(|name| serde_json::json!({"name": name, "root": root.join(name)}))
        .collect();
    std::fs::write(
        &manifest,
        serde_json::json!({"version": 1, "repos": repos}).to_string(),
    )
    .unwrap();

    // A provider manifest that will not parse is part of the answer's
    // incompleteness: what it would have proven reads as a namesake.
    write(&root.join("serde_repo"), "package.json", "{ not json");

    let report = federate_impact(&manifest, "register_engine", None, 200).unwrap();
    assert!(
        report
            .walk_incomplete_reasons
            .iter()
            .any(|reason| reason.starts_with("serde_repo: package.json is not valid JSON")),
        "{:?}",
        report.walk_incomplete_reasons
    );
    assert!(report.walk_incomplete.is_some());
    assert!(!report.complete, "manifest gap must set complete=false");
    assert!(
        report.all_repos_examined,
        "all repos were examined despite manifest gap"
    );
    assert!(
        report
            .honesty
            .caveats
            .iter()
            .any(|c| c.category() == devmap_query::HonestyCategory::ManifestGap),
        "expected ManifestGap caveat: {:?}",
        report.honesty
    );
    assert_eq!(
        report.walk_incomplete_reasons.len(),
        report.honesty.caveats.len(),
        "walk_incomplete_reasons must mirror honesty.caveats"
    );
    assert_eq!(
        report.repos_queried, 4,
        "degraded: {:?}",
        report.repos_degraded
    );
    assert!(
        report.defining_repos.iter().all(|def| def.repo == "gus")
            && !report.defining_repos.is_empty(),
        "{:?}",
        report.defining_repos
    );
    for (repo, file) in [("dc", "rust/engine/src/lib.rs"), ("ws", "app/src/main.rs")] {
        let call = report
            .hits
            .iter()
            .find(|hit| {
                hit.repo == repo
                    && hit.file_path == file
                    && hit.kind == FederatedHitKind::ImportAndCall
            })
            .unwrap_or_else(|| {
                panic!(
                    "no import-and-call hit in {repo}/{file}: {:#?}",
                    report.hits
                )
            });
        // Proven by the manifest, not by the imported name matching the target.
        assert!(
            call.evidence.contains("Cargo.toml") && call.evidence.contains("`gus`"),
            "{repo}/{file}: the call is not tied to the path dependency: {}",
            call.evidence
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
