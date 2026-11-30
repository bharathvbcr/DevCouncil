//! A call is credited to a sibling repository's definition only when the
//! file imports the package that holds the definition, not merely some module
//! of the repository.
//!
//! Measured 2026-11-28: `devmap federate impact Store` scored Manvi's
//! `manvi/agents/agents.go` `import_and_call` at 0.85 because the file imports
//! `github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags` — a
//! package that defines no `Store` — and calls an unrelated `Store`. A 0.85
//! reads as a caller to every agent that sees it.

use std::path::{Path, PathBuf};

use devmap_query::federate_impact;
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

/// A counter as well as pid and time: tests run on parallel threads of one
/// process, and macOS's clock is coarse enough for two to read the same time.
static SEQUENCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn scratch(tag: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "devmap-defining-package-{tag}-{seq}-{}-{}",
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

fn kind_of(hit: &devmap_query::FederatedImpactHit) -> String {
    serde_json::to_value(hit.kind)
        .unwrap()
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn an_import_of_a_sibling_package_without_the_definition_is_not_a_proven_caller() {
    let root = scratch("go");
    let lib = root.join("lib");
    write(&lib, "go.mod", "module acme.dev/lib\n\ngo 1.22\n");
    write(
        &lib,
        "flags/flags.go",
        "package flags\n\nfunc Parse() int { return 0 }\n",
    );
    write(
        &lib,
        "store/store.go",
        "package store\n\nfunc NewStore() int { return 1 }\n",
    );

    let svc = root.join("svc");
    write(&svc, "go.mod", "module acme.dev/svc\n\ngo 1.22\n");
    // Imports a package of `lib` that does not define `NewStore`, and calls a
    // `NewStore` that belongs to someone else entirely.
    write(
        &svc,
        "unrelated.go",
        "package svc\n\nimport (\n\t\"acme.dev/lib/flags\"\n\t\"example.com/other\"\n)\n\nfunc A() int { return flags.Parse() + other.NewStore() }\n",
    );
    // Imports the package that does define it.
    write(
        &svc,
        "caller.go",
        "package svc\n\nimport \"acme.dev/lib/store\"\n\nfunc B() int { return store.NewStore() }\n",
    );
    index(&lib);
    index(&svc);

    let manifest = root.join("workspace.json");
    std::fs::write(
        &manifest,
        serde_json::json!({"version": 1, "repos": [
            {"name": "lib", "root": lib},
            {"name": "svc", "root": svc},
        ]})
        .to_string(),
    )
    .unwrap();
    let report = federate_impact(&manifest, "NewStore", None, 200).unwrap();

    let caller: Vec<_> = report
        .hits
        .iter()
        .filter(|hit| hit.file_path == "caller.go" && kind_of(hit) == "import_and_call")
        .collect();
    assert!(
        !caller.is_empty() && caller.iter().all(|hit| hit.confidence >= 0.85),
        "the importer of the defining package is a proven caller: {:#?}",
        report.hits
    );

    let unrelated: Vec<_> = report
        .hits
        .iter()
        .filter(|hit| hit.file_path == "unrelated.go" && hit.matched_name == "NewStore")
        .collect();
    assert!(
        !unrelated.is_empty(),
        "the call is still reported, at its own tier: {:#?}",
        report.hits
    );
    for hit in &unrelated {
        assert_eq!(
            kind_of(hit),
            "defining_repo_import_and_call",
            "importing `lib/flags` proves nothing about `lib/store`: {hit:#?}"
        );
        assert!(hit.confidence < 0.7, "{hit:#?}");
        assert!(
            hit.evidence.contains("acme.dev/lib/flags"),
            "the evidence names what was imported: {}",
            hit.evidence
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A name imported from a module no registered repository is shown to provide
/// is a namesake with a hint, not a proven call: `import { Store } from
/// "some-npm-package"` says nothing about which repository's `Store` it is.
#[test]
fn a_name_imported_from_an_unproven_module_does_not_prove_a_call() {
    let root = scratch("unproven");
    let lib = root.join("lib");
    write(&lib, "go.mod", "module acme.dev/lib\n\ngo 1.22\n");
    write(
        &lib,
        "store/store.go",
        "package store\n\nfunc NewStore() int { return 1 }\n",
    );
    let app = root.join("app");
    write(
        &app,
        "main.py",
        "from vendor_pkg import NewStore\n\n\ndef run():\n    return NewStore()\n",
    );
    index(&lib);
    index(&app);
    let manifest = root.join("workspace.json");
    std::fs::write(
        &manifest,
        serde_json::json!({"version": 1, "repos": [
            {"name": "lib", "root": lib},
            {"name": "app", "root": app},
        ]})
        .to_string(),
    )
    .unwrap();
    let report = federate_impact(&manifest, "NewStore", None, 200).unwrap();
    let calls: Vec<_> = report
        .hits
        .iter()
        .filter(|hit| {
            hit.repo == "app" && hit.file_path == "main.py" && kind_of(hit).ends_with("call")
        })
        .collect();
    assert!(!calls.is_empty(), "{:#?}", report.hits);
    for hit in calls {
        assert_eq!(kind_of(hit), "namesake_call", "{hit:#?}");
        assert!(hit.confidence < 0.6, "{hit:#?}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A re-export is reached when the facade that republishes the name is what
/// the importer depends on: the definition scan counts the facade's `pub use`
/// as a declaration of the name, so the path dependency on the facade reaches
/// a defining file.
#[test]
fn a_call_through_a_rust_facade_reaches_the_reexported_definition() {
    let root = scratch("facade");
    let lib = root.join("lib");
    write(
        &lib,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/inner\", \"crates/facade\"]\n",
    );
    write(
        &lib,
        "crates/inner/Cargo.toml",
        "[package]\nname = \"inner\"\n",
    );
    write(
        &lib,
        "crates/inner/src/lib.rs",
        "pub fn register_engine() {}\n",
    );
    write(
        &lib,
        "crates/facade/Cargo.toml",
        "[package]\nname = \"facade\"\n\n[dependencies]\ninner = { path = \"../inner\" }\n",
    );
    write(
        &lib,
        "crates/facade/src/lib.rs",
        "pub use inner::register_engine;\n",
    );
    let app = root.join("app");
    write(
        &app,
        "Cargo.toml",
        "[package]\nname = \"app\"\n\n[dependencies]\nfacade = { path = \"../lib/crates/facade\" }\n",
    );
    write(
        &app,
        "src/main.rs",
        "use facade::register_engine;\n\nfn main() {\n    register_engine();\n}\n",
    );
    index(&lib);
    index(&app);
    let manifest = root.join("workspace.json");
    std::fs::write(
        &manifest,
        serde_json::json!({"version": 1, "repos": [
            {"name": "lib", "root": lib},
            {"name": "app", "root": app},
        ]})
        .to_string(),
    )
    .unwrap();
    let report = federate_impact(&manifest, "register_engine", None, 200).unwrap();
    assert!(
        report
            .defining_repos
            .iter()
            .any(|definition| definition.file_path == "crates/facade/src/lib.rs"),
        "the facade's `pub use` is a declaration of the name: {:#?}",
        report.defining_repos
    );
    assert!(
        report.hits.iter().any(|hit| hit.repo == "app"
            && hit.file_path == "src/main.rs"
            && kind_of(hit) == "import_and_call"),
        "{:#?}",
        report.hits
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A Python function is importable from its module whether or not `__all__`
/// lists it: `__all__` governs `from m import *` and nothing else. The
/// extractor records `__all__` membership as `is_exported`, and requiring it
/// meant no Python definition was ever found — every Python caller, however
/// well its import was proven, came back a namesake.
#[test]
fn a_python_module_function_is_a_definition_without_dunder_all() {
    let root = scratch("python-def");
    let lib = root.join("lib");
    write(
        &lib,
        "pkg/__init__.py",
        "def shared_helper(rows):\n    return sum(rows)\n\n\ndef _private(rows):\n    return 0\n",
    );
    let app = root.join("app");
    write(
        &app,
        "main.py",
        "from pkg import shared_helper, _private\n\n\ndef run(rows):\n    _private(rows)\n    return shared_helper(rows)\n",
    );
    index(&lib);
    index(&app);
    let manifest = root.join("workspace.json");
    std::fs::write(
        &manifest,
        serde_json::json!({"version": 1, "repos": [
            {"name": "lib", "root": lib},
            {"name": "app", "root": app},
        ]})
        .to_string(),
    )
    .unwrap();

    let report = federate_impact(&manifest, "shared_helper", None, 200).unwrap();
    assert!(
        report
            .defining_repos
            .iter()
            .any(|def| def.repo == "lib" && def.file_path == "pkg/__init__.py"),
        "the module function is not a definition: {:?}",
        report.defining_repos
    );
    let call = report
        .hits
        .iter()
        .find(|hit| hit.repo == "app" && kind_of(hit) == "import_and_call")
        .unwrap_or_else(|| panic!("the proven call is not import_and_call: {:#?}", report.hits));
    assert!(call.confidence >= 0.85, "{call:?}");

    // A leading underscore is Python's own "not for importers" mark.
    let private = federate_impact(&manifest, "_private", None, 200).unwrap();
    assert!(
        private.defining_repos.is_empty(),
        "an underscore name was counted as a definition: {:?}",
        private.defining_repos
    );
    let _ = std::fs::remove_dir_all(&root);
}
