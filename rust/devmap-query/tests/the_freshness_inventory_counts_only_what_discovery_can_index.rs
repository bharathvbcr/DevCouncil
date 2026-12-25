//! The staleness check and the walk that fills the index must cover one tree.
//!
//! Discovery honours the Cache Directory Tagging Standard: `collect_sources`
//! prunes any directory holding a `CACHEDIR.TAG` whose first 43 bytes are the
//! standard's signature, whole, without descending (K7). cargo, pip, uv,
//! ccache, tox, ruff and pytest all write one, and a build cache is not source.
//!
//! `freshness::inventory` did not. It ran `git ls-files --cached` plus
//! `git ls-files --others --exclude-standard` and filtered the result through
//! `is_runtime_or_generated_file`, a pure function of the path string that
//! cannot open a `CACHEDIR.TAG`. So a tagged cache directory that no
//! `.gitignore` happens to cover was skipped by the walk — never indexed — and
//! counted by the fingerprint, which then moved on every write into it.
//!
//! The map is permanently stale on files it deliberately never indexes:
//! `dev map --if-stale`, `--watch` and `verify` rebuild forever and never
//! converge, and each rebuild rewrites the stamp they will disagree with again.
//! Live example on this workspace at the time of writing: `rust/.gitignore`
//! carries `/target/`, which does not match `rust/target-laneA`, and
//! `git ls-files --others --exclude-standard` listed 58,428 paths under
//! `rust/target-lane*` — all of them tagged, none of them indexed.
//!
//! The two questions are answered by two different walks on purpose (git is far
//! faster than a filesystem walk for the inventory), so nothing makes them agree
//! automatically. This test is what makes them agree.

use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_query::freshness::{content_fingerprint, inventory, InventoryLimits, InventorySource};

/// A repository with one real source file and one tagged cache directory, and
/// deliberately **no** `.gitignore`: an ignored cache is invisible to
/// `git ls-files` already, so it proves nothing. The bug lives in the gap
/// between "the tool said this is a cache" and "git was never told".
fn tagged_cache_repo(label: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-cachetag-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("target-lane9/debug")).unwrap();
    std::fs::write(root.join("src/app.py"), b"def app():\n    return 1\n").unwrap();
    // The exact signature line cargo and friends write, plus the human comment
    // the standard recommends. Checked by signature rather than by filename, so
    // the bytes are load-bearing.
    std::fs::write(
        root.join("target-lane9/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n\
         # This file is a cache directory tag created by a build tool.\n",
    )
    .unwrap();
    std::fs::write(
        root.join("target-lane9/debug/artifact.py"),
        b"def artifact():\n    return 2\n",
    )
    .unwrap();

    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "cachetag@example.invalid"]);
    git(&["config", "user.name", "cachetag"]);
    git(&["add", "src/app.py"]);
    git(&["commit", "-qm", "one real source file"]);
    root
}

/// Everything discovery would index, repo-relative.
fn discovered(root: &Path) -> Vec<String> {
    devmap_extract::collect_sources(root)
        .expect("the discovery walk runs")
        .into_iter()
        .map(|(path, _)| path)
        .collect()
}

#[test]
fn a_tagged_cache_directory_is_absent_from_the_inventory_because_it_is_absent_from_the_index() {
    let root = tagged_cache_repo("inventory");

    // The premise, stated rather than assumed: the cache is not gitignored, so
    // git lists it, and the walk skips it anyway.
    let untracked = Command::new("git")
        .args(["ls-files", "--others", "--exclude-standard"])
        .current_dir(&root)
        .output()
        .expect("git runs");
    let listed = String::from_utf8_lossy(&untracked.stdout);
    assert!(
        listed.contains("target-lane9/debug/artifact.py"),
        "premise: an unignored cache directory is listed by git: {listed:?}"
    );

    let walked = discovered(&root);
    assert!(
        walked.iter().any(|path| path == "src/app.py"),
        "premise: real sources are discovered: {walked:?}"
    );
    assert!(
        !walked.iter().any(|path| path.starts_with("target-lane9/")),
        "premise: discovery prunes a CACHEDIR.TAG directory whole: {walked:?}"
    );

    let listing = inventory(&root, InventoryLimits::default());
    assert_eq!(listing.source, InventorySource::Git);
    assert!(
        listing.files.iter().any(|path| path == "src/app.py"),
        "the real source must stay in the inventory: {:?}",
        listing.files
    );
    let counted: Vec<&String> = listing
        .files
        .iter()
        .filter(|path| path.starts_with("target-lane9/"))
        .collect();
    assert!(
        counted.is_empty(),
        "freshness counted {} path(s) inside a tagged cache directory that discovery \
         will never index, so the map can never stop being stale: {counted:?}",
        counted.len()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn writing_only_inside_a_tagged_cache_directory_does_not_move_the_content_fingerprint() {
    let root = tagged_cache_repo("fingerprint");

    // `persist_cache=false`: the memo is advisory, and a test must not leave one
    // behind that the next test reads as authoritative.
    let before = content_fingerprint(
        &root,
        &inventory(&root, InventoryLimits::default()).files,
        false,
    );

    // A build writes into its own cache. Nothing a `dev map` run would index has
    // changed, so nothing the map answers can have changed either.
    std::fs::write(
        root.join("target-lane9/debug/artifact.py"),
        b"def artifact():\n    return 3\n",
    )
    .unwrap();
    std::fs::write(root.join("target-lane9/debug/fresh.json"), b"{}\n").unwrap();

    let after = content_fingerprint(
        &root,
        &inventory(&root, InventoryLimits::default()).files,
        false,
    );
    assert_eq!(
        before, after,
        "a write no walk will ever read marked the map stale; every rebuild \
         re-stamps a fingerprint the next build will disagree with again"
    );

    // …and the check still has teeth: an edit to indexed source must move it.
    std::fs::write(root.join("src/app.py"), b"def app():\n    return 99\n").unwrap();
    let edited = content_fingerprint(
        &root,
        &inventory(&root, InventoryLimits::default()).files,
        false,
    );
    assert_ne!(
        before, edited,
        "skipping cache directories must not blind the fingerprint to real edits"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The second shape of the same disagreement, found by attacking the pair
/// rather than by re-reading the cache rule.
///
/// Discovery refuses a symlink whose target resolves outside the repository —
/// `preview` and `classify_pending_entry` have always refused such a path, and
/// `collect_sources_with_report` now does too, recording it as
/// `DiscoverySkipReason::EscapesRoot`. `git ls-files` lists the link (it is a
/// tracked mode-120000 entry), and `keep_indexable`'s final `is_file()` follows
/// it, so the inventory counted a file discovery will never index and hashed
/// bytes the map does not describe.
///
/// Measured with the release binary before the fix, on the fixture below:
///
/// ```text
/// devmap build      files_indexed: 1   discovery_refused_files: 1   (paths: a.py)
/// devmap freshness  files: 2           c2:496ee98036e5aaad…
/// # edit the file OUTSIDE the repository, through the in-tree symlink
/// devmap freshness  files: 2           c2:8bcb1a2b56f64d37…
/// ```
///
/// The direction is the same as the cache case and so is the cost: the map
/// reads stale on a file it deliberately never indexed, so `--if-stale`,
/// `--watch` and `verify` rebuild on a change they cannot absorb.
#[test]
fn a_symlink_out_of_the_repository_is_absent_from_the_inventory_too() {
    let base = std::env::temp_dir().join(format!(
        "devmap-escapelink-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let root = base.join("repo");
    let outside = base.join("elsewhere");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("s.py"), "SECRET_V1 = 1\n").unwrap();
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("s.py"), root.join("esc.py")).unwrap();
    #[cfg(windows)]
    std::os::windows::fs::symlink_file(outside.join("s.py"), root.join("esc.py")).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "-A"],
        vec![
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "x",
        ],
    ] {
        let ok = Command::new("git")
            .args(&args)
            .current_dir(&root)
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("skipped: git is unavailable here");
            let _ = std::fs::remove_dir_all(&base);
            return;
        }
    }

    // The premise, checked rather than assumed: git really does list the link,
    // so the inventory has something to wrongly keep.
    let listed = Command::new("git")
        .args(["ls-files"])
        .current_dir(&root)
        .output()
        .expect("git ls-files");
    let listed = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listed.contains("esc.py"),
        "the fixture must have a tracked symlink for this to mean anything: {listed}"
    );

    let indexed = discovered(&root);
    assert!(
        !indexed.iter().any(|path| path == "esc.py"),
        "discovery must refuse the escaping symlink, or this test is about \
         something else: {indexed:?}"
    );

    let listing = inventory(&root, InventoryLimits::default());
    assert!(matches!(listing.source, InventorySource::Git));
    assert!(
        !listing.files.iter().any(|path| path == "esc.py"),
        "the inventory counted a file discovery refuses to index: {:?}",
        listing.files
    );

    // And the digest must not move when a file outside the repository does.
    let before = content_fingerprint(&root, &listing.files, false);
    std::fs::write(outside.join("s.py"), "SECRET_V2 = 2\n").unwrap();
    let after = content_fingerprint(&root, &listing.files, false);
    assert_eq!(
        before, after,
        "editing a file outside the repository moved this repository's content \
         fingerprint, so the map reads stale on a change it can never absorb"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// The third shape, from the extractor's side: on Unix `\` is a byte of a file
/// name, and discovery refuses `src/a\b.py` rather than fold it onto the real
/// `src/a/b.py` (`devmap_extract::repo_relative_key`). `ls_files` folded it, so
/// the inventory listed `src/a/b.py` twice and hashed the real file under the
/// impostor's entry: the two walks disagreed on what the tree holds.
#[cfg(unix)]
#[test]
fn a_backslash_name_on_unix_is_absent_from_the_inventory_as_from_the_index() {
    let root = std::env::temp_dir().join(format!(
        "devmap-backslash-inventory-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("src/a")).unwrap();
    std::fs::write(root.join("src/a/b.py"), "def real():\n    return 1\n").unwrap();
    std::fs::write(root.join("src/a\\b.py"), "def impostor():\n    return 2\n").unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "-A"],
        vec![
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "x",
        ],
    ] {
        let output = Command::new("git")
            .args(&args)
            .current_dir(&root)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let listed = Command::new("git")
        .args(["ls-files", "-z"])
        .current_dir(&root)
        .output()
        .expect("git ls-files");
    assert!(
        listed
            .stdout
            .split(|byte| *byte == 0)
            .any(|entry| entry == b"src/a\\b.py"),
        "premise: git tracks the backslash name verbatim: {:?}",
        String::from_utf8_lossy(&listed.stdout)
    );
    assert_eq!(
        discovered(&root),
        ["src/a/b.py"],
        "premise: discovery refuses the backslash name"
    );

    let listing = inventory(&root, InventoryLimits::default());
    assert_eq!(listing.source, InventorySource::Git);
    assert_eq!(
        listing.files,
        ["src/a/b.py"],
        "the inventory must hold exactly what discovery indexes, each once"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_tracked_file_under_vendor_changes_the_freshness_fingerprint_iff_it_changes_the_index() {
    let root = std::env::temp_dir().join(format!(
        "devmap-vendor-freshness-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/app.py"), "def app():\n    return 1\n").unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "vendor@example.invalid"]);
    git(&["config", "user.name", "vendor"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "base"]);

    let base_digests = devmap_query::freshness::compute(&root, InventoryLimits::default(), false);
    assert!(base_digests.unavailable_reason.is_empty());

    // 1. Tracked non-indexable files under `vendor/` (excluded `vendor/grammars/`
    // and generic binary `vendor/blob.bin`) do NOT enter the index, so they
    // must NOT change the freshness fingerprint.
    std::fs::create_dir_all(root.join("vendor/grammars/cobol")).unwrap();
    std::fs::write(
        root.join("vendor/grammars/cobol/parser.c"),
        "void cobol_parse(void) {}\n",
    )
    .unwrap();
    std::fs::write(root.join("vendor/blob.bin"), [0u8, 1, 2, 3]).unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "non-indexable vendor files"]);

    let walked_non_indexable = discovered(&root);
    assert!(
        !walked_non_indexable
            .iter()
            .any(|p| p.starts_with("vendor/")),
        "premise: non-indexable vendor files are absent from discovery: {walked_non_indexable:?}"
    );
    let after_non_indexable =
        devmap_query::freshness::compute(&root, InventoryLimits::default(), false);
    assert_eq!(
        after_non_indexable.indexed_hash, base_digests.indexed_hash,
        "non-indexable tracked vendor files must not move indexed_hash"
    );
    assert_eq!(
        after_non_indexable.content_fingerprint, base_digests.content_fingerprint,
        "non-indexable tracked vendor files must not move content_fingerprint"
    );

    // 2. A tracked source file under `vendor/` (`vendor/lib.go`) IS indexed by
    // discovery, so it MUST change the freshness fingerprint.
    std::fs::create_dir_all(root.join("vendor")).unwrap();
    std::fs::write(
        root.join("vendor/lib.go"),
        "package vendor\n\nfunc Helper() int { return 1 }\n",
    )
    .unwrap();
    git(&["add", "-A"]);
    git(&["commit", "-qm", "tracked indexable vendor source"]);

    let walked_with_vendor = discovered(&root);
    assert!(
        walked_with_vendor.iter().any(|p| p == "vendor/lib.go"),
        "premise: discovery indexes tracked vendor/lib.go: {walked_with_vendor:?}"
    );
    let after_vendor_go =
        devmap_query::freshness::compute(&root, InventoryLimits::default(), false);
    assert_ne!(
        after_vendor_go.indexed_hash, base_digests.indexed_hash,
        "indexed tracked vendor/lib.go must change indexed_hash"
    );
    assert_ne!(
        after_vendor_go.content_fingerprint, base_digests.content_fingerprint,
        "indexed tracked vendor/lib.go must change content_fingerprint"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_capped_inventory_digest_carries_inventory_capped_from_and_is_never_fresh() {
    let root = std::env::temp_dir().join(format!(
        "devmap-capped-freshness-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    for name in ["a.py", "b.py", "c.py"] {
        std::fs::write(root.join("src").join(name), "def f():\n    return 1\n").unwrap();
    }
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&root)
            .output()
            .expect("git runs");
        assert!(output.status.success());
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "capped@example.invalid"]);
    git(&["config", "user.name", "capped"]);
    git(&["add", "-A"]);
    git(&["commit", "-qm", "three files"]);

    let digests = devmap_query::freshness::compute(
        &root,
        InventoryLimits {
            include_untracked: true,
            max_indexed_files: 1,
        },
        false,
    );
    let json = serde_json::to_value(&digests).unwrap();
    assert_eq!(
        json.get("inventory_capped_from"),
        Some(&serde_json::json!(3)),
        "capped digests must record inventory_capped_from: {json}"
    );
    assert!(
        !digests.unavailable_reason.is_empty() && digests.unavailable_reason.contains("capped"),
        "a capped inventory digest must never read as fresh/complete: {digests:?}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A link to a secret file is indexed under the file's own name only, so the
/// inventory does not list the link either.
#[cfg(unix)]
#[test]
fn a_link_to_a_secret_file_is_absent_from_the_inventory_too() {
    let root = tagged_cache_repo("linked-secret");
    std::fs::create_dir_all(root.join("secrets")).unwrap();
    std::fs::write(root.join("secrets/db.py"), "def opened():\n    return 1\n").unwrap();
    std::os::unix::fs::symlink("../secrets/db.py", root.join("src/db.py")).unwrap();
    for args in [["init", "-q"], ["add", "-A"]] {
        let status = Command::new("git").args(args).current_dir(&root).status();
        assert!(status.unwrap().success());
    }
    let listing = inventory(&root, InventoryLimits::default());
    assert!(matches!(listing.source, InventorySource::Git));
    for (path, listed) in [("secrets/db.py", true), ("src/db.py", false)] {
        assert_eq!(
            listing.files.iter().any(|file| file == path),
            listed,
            "{path}"
        );
        assert_eq!(
            discovered(&root).iter().any(|file| file == path),
            listed,
            "{path}"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}
