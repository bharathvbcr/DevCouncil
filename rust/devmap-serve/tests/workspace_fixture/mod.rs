//! A two-repository workspace on disk for the workspace tools.
//!
//! `app` is a git repository that imports `pkg.shared_helper` from `lib`, a
//! sibling directory whose Python package `pkg` declares it. Both are indexed
//! into their standard store paths, and `app`'s own registry (written by the
//! same `Workspace::update` that `devmap workspace add` uses) declares both.
//! The registry is untracked, so it is trusted; [`Fixture::track_registry`]
//! commits it, which makes it a manifest someone else wrote.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use devmap_store::{GenerationWriteOpts, Store};

static SEQUENCE: AtomicU32 = AtomicU32::new(0);

pub struct Fixture {
    pub base: PathBuf,
    /// The registry owner, the root the calls pass as `repo_path`.
    pub app: PathBuf,
    /// The sibling outside `app`'s directory.
    pub lib: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn git(root: &Path, args: &[&str]) -> bool {
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Ada")
        .env("GIT_AUTHOR_EMAIL", "ada@example.com")
        .env("GIT_COMMITTER_NAME", "Ada")
        .env("GIT_COMMITTER_EMAIL", "ada@example.com")
        .output()
        .is_ok_and(|out| out.status.success())
}

/// Index `files` (repository-relative path, source) into `root`'s store.
pub fn index(root: &Path, files: &[(&str, &str)]) {
    for (path, source) in files {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, source).unwrap();
    }
    // The whole tree, as `devmap build` reads it: whether a Python
    // definition is exported is decided after every file is walked.
    let extractions = devmap_extract::extract_tree(root).unwrap();
    let resolution = devmap_resolve::Resolver::new()
        .resolve_all(&extractions)
        .unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let db = devmap_extract::paths::store_path(root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    Store::open(&db)
        .unwrap()
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();
}

impl Fixture {
    /// `None` when git is unavailable: the trust decision needs it, and a
    /// caller reports that as a skipped check rather than a pass.
    pub fn new(label: &str) -> Option<Self> {
        let seq = SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let base = std::env::temp_dir().join(format!(
            "devmap-ws-tools-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).ok()?;
        let base = base.canonicalize().ok()?;
        let app = base.join("app");
        let lib = base.join("lib");
        std::fs::create_dir_all(&app).ok()?;
        std::fs::create_dir_all(&lib).ok()?;
        if !git(&app, &["init", "--initial-branch=main"]) {
            return None;
        }
        index(
            &lib,
            &[
                (
                    "pkg/__init__.py",
                    "def shared_helper(rows):\n    return sum(rows)\n",
                ),
                ("pkg/other.py", "def unrelated():\n    return 0\n"),
            ],
        );
        index(
            &app,
            &[(
                "main.py",
                "from pkg import shared_helper\n\n\ndef run(rows):\n    return shared_helper(rows)\n",
            )],
        );
        for (name, root) in [("app", &app), ("lib", &lib)] {
            let (added, _) = devmap_query::workspace::Workspace::update(&app, |workspace| {
                workspace.add(name.to_string(), root.clone())
            })
            .ok()?;
            added.ok()?;
        }
        Some(Self { base, app, lib })
    }

    pub fn registry(&self) -> PathBuf {
        devmap_query::workspace::workspace_path(&self.app)
    }

    /// Commit the registry, so Git tracks it.
    pub fn track_registry(&self) -> bool {
        let registry = self.registry();
        let rel = registry.strip_prefix(&self.app).unwrap();
        git(&self.app, &["add", "-f", "--", rel.to_str().unwrap()])
            && git(&self.app, &["commit", "-m", "registry", "--no-gpg-sign"])
    }
}

/// An unindexed polyrepo container directory holding `.devmap/workspace.json`
/// without a root `devmap.sqlite`, with indexed child repositories `app` and `lib`.
pub struct PolyrepoFixture {
    /// The unindexed polyrepo parent directory owning `.devmap/workspace.json`.
    pub root: PathBuf,
    /// Indexed child repository `app` importing `pkg.shared_helper` from `lib`.
    pub app: PathBuf,
    /// Indexed child repository `lib` defining `pkg.shared_helper`.
    pub lib: PathBuf,
}

impl Drop for PolyrepoFixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl PolyrepoFixture {
    pub fn new(label: &str) -> Option<Self> {
        let seq = SEQUENCE.fetch_add(1, Ordering::SeqCst);
        let root = std::env::temp_dir().join(format!(
            "devmap-polyrepo-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).ok()?;
        let root = root.canonicalize().ok()?;
        let app = root.join("app");
        let lib = root.join("lib");
        std::fs::create_dir_all(&app).ok()?;
        std::fs::create_dir_all(&lib).ok()?;
        if !git(&root, &["init", "--initial-branch=main"]) {
            return None;
        }
        if !git(&app, &["init", "--initial-branch=main"]) {
            return None;
        }
        if !git(&lib, &["init", "--initial-branch=main"]) {
            return None;
        }
        index(
            &lib,
            &[
                (
                    "pkg/__init__.py",
                    "def shared_helper(rows):\n    return sum(rows)\n",
                ),
                ("pkg/other.py", "def unrelated():\n    return 0\n"),
            ],
        );
        index(
            &app,
            &[(
                "main.py",
                "from pkg import shared_helper\n\n\ndef run(rows):\n    return shared_helper(rows)\n",
            )],
        );
        for (name, member) in [("app", &app), ("lib", &lib)] {
            let (added, _) = devmap_query::workspace::Workspace::update(&root, |workspace| {
                workspace.add(name.to_string(), member.clone())
            })
            .ok()?;
            added.ok()?;
        }
        assert!(
            !devmap_extract::paths::store_path(&root).exists(),
            "polyrepo parent must not have a root SQLite store"
        );
        Some(Self { root, app, lib })
    }

    pub fn registry(&self) -> PathBuf {
        devmap_query::workspace::workspace_path(&self.root)
    }
}
