//! Which `Cargo.lock` `build.rs` stamps grammar versions from.
//!
//! `src/build_lockfile.rs` is the build script's own code, included here by
//! path, so these tests exercise the choice the build script makes. The case
//! they exist for is a vendored copy: Waylode builds
//! `src-tauri/vendored/devmap-accuracy-smoke` as a workspace of its own, and the
//! nearest ancestor lockfile of `src-tauri/vendored/devmap-extract` is the app's
//! `src-tauri/Cargo.lock`, where `parse` is off. The build failed there with
//! "tree-sitter-typescript is absent from .../src-tauri/Cargo.lock" and nothing
//! named a way out.

#[path = "../src/build_lockfile.rs"]
#[allow(dead_code)]
mod lockfile;

use lockfile::{grammar_lockfile, grammar_versions, GRAMMARS, LOCKFILE_ENV};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn scratch(label: &str) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-extract-grammar-lockfile-{}-{}-{label}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    if dir.exists() {
        std::fs::remove_dir_all(&dir).expect("stale scratch is removable");
    }
    std::fs::create_dir_all(&dir).expect("scratch is creatable");
    dir
}

fn lock_listing(packages: &[&str]) -> String {
    let mut out = String::from("version = 4\n");
    for name in packages {
        out.push_str(&format!(
            "\n[[package]]\nname = \"{name}\"\nversion = \"9.8.7\"\n"
        ));
    }
    out
}

fn every_grammar() -> Vec<&'static str> {
    GRAMMARS.iter().map(|(package, _)| *package).collect()
}

/// `root/src-tauri/Cargo.lock` lists two grammars (`parse` off, a highlighter's
/// grammars only); `root/src-tauri/vendored/devmap-accuracy-smoke/Cargo.lock`
/// lists all of them. Returns `(root, devmap-extract's manifest dir, the
/// smoke crate's lockfile)`.
fn waylode_layout() -> (PathBuf, PathBuf, PathBuf) {
    let root = scratch("waylode");
    let app = root.join("src-tauri");
    let extract = app.join("vendored/devmap-extract");
    let smoke = app.join("vendored/devmap-accuracy-smoke");
    std::fs::create_dir_all(&extract).unwrap();
    std::fs::create_dir_all(&smoke).unwrap();
    std::fs::write(
        app.join("Cargo.lock"),
        lock_listing(&["tree-sitter-python", "tree-sitter-javascript"]),
    )
    .unwrap();
    let smoke_lock = smoke.join("Cargo.lock");
    std::fs::write(&smoke_lock, lock_listing(&every_grammar())).unwrap();
    (root, extract, smoke_lock)
}

#[test]
fn a_vendored_copy_without_the_override_refuses_and_names_the_override() {
    let (root, extract, _) = waylode_layout();
    let chosen = grammar_lockfile(&extract, None).expect("an ancestor lockfile exists");
    assert_eq!(chosen, root.join("src-tauri/Cargo.lock"));
    let text = std::fs::read_to_string(&chosen).unwrap();
    let err = grammar_versions(&text, &chosen).expect_err("the app's lockfile lacks grammars");
    assert!(err.contains("tree-sitter-typescript is absent"), "{err}");
    assert!(
        err.contains(LOCKFILE_ENV),
        "the refusal names the way out: {err}"
    );
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn the_override_names_the_builds_own_lockfile_and_every_grammar_is_stamped_from_it() {
    let (root, extract, smoke_lock) = waylode_layout();
    let chosen = grammar_lockfile(&extract, Some(&smoke_lock)).expect("the override is a file");
    assert_eq!(chosen, smoke_lock);
    let text = std::fs::read_to_string(&chosen).unwrap();
    let stamped = grammar_versions(&text, &chosen).expect("every grammar is listed");
    assert_eq!(stamped.len(), GRAMMARS.len());
    assert!(stamped.iter().all(|(_, version)| version == "9.8.7"));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn an_override_that_is_relative_or_missing_is_refused_not_ignored() {
    let (root, extract, _) = waylode_layout();
    let relative = grammar_lockfile(&extract, Some(Path::new("Cargo.lock")))
        .expect_err("a relative path is ambiguous for a build script");
    assert!(relative.contains("not an absolute path"), "{relative}");
    let missing = root.join("nowhere/Cargo.lock");
    let err = grammar_lockfile(&extract, Some(&missing)).expect_err("a missing file");
    assert!(err.contains("is not a file"), "{err}");
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn without_the_override_the_nearest_ancestor_lockfile_is_read() {
    let root = scratch("nearest");
    let inner = root.join("a/b");
    std::fs::create_dir_all(&inner).unwrap();
    std::fs::write(root.join("Cargo.lock"), "outer").unwrap();
    std::fs::write(root.join("a/Cargo.lock"), "inner").unwrap();
    assert_eq!(
        grammar_lockfile(&inner, None).unwrap(),
        root.join("a/Cargo.lock")
    );
    std::fs::remove_dir_all(root).unwrap();
}

/// The versions this build was stamped with are the ones the workspace
/// lockfile lists, read by the same code.
#[cfg(feature = "parse")]
#[test]
fn this_build_was_stamped_from_the_workspace_lockfile() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let lock_path = manifest_dir.join("../Cargo.lock");
    let text = std::fs::read_to_string(&lock_path).expect("the workspace lockfile is readable");
    let stamped = grammar_versions(&text, &lock_path).expect("the workspace lists every grammar");
    let python = stamped
        .iter()
        .find(|(name, _)| *name == "DEVMAP_GRAMMAR_PYTHON_VERSION")
        .map(|(_, v)| v.as_str());
    assert_eq!(python, Some(env!("DEVMAP_GRAMMAR_PYTHON_VERSION")));
    let rust = stamped
        .iter()
        .find(|(name, _)| *name == "DEVMAP_GRAMMAR_RUST_VERSION")
        .map(|(_, v)| v.as_str());
    assert_eq!(rust, Some(env!("DEVMAP_GRAMMAR_RUST_VERSION")));
}
