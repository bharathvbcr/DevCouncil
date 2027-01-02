//! The workspace registry `devmap workspace add` writes is trusted to name
//! repositories anywhere — but only while Git does not track it — and every
//! cross-repository query opens stores through the one guarded loader.
//!
//! Measured 2026-11-28: `devmap federate status` refused every one of the 21
//! repositories in the real registry, because it confined roots to the
//! manifest's own directory (`.devmap/`), which by construction holds none.
//! `devmap workspace search` and `links` read the same file with no guard at
//! all. One file, two trust postures.
//!
//! The trust is anchored where the threat is: a registry a cloned repository
//! *commits* is somebody else's, and must not make an agent in it read a
//! private sibling's index. Untracked, it was written by `workspace add` on
//! this machine.

use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

/// A counter as well as pid and time: tests run on parallel threads of one
/// process, and macOS's clock is coarse enough for two to read the same time.
static SEQUENCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn scratch(tag: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "devmap-registry-trust-{tag}-{seq}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn index(repo: &Path, rel: &str, body: &str) {
    let path = repo.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, body).unwrap();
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

fn devmap(root: &Path, args: &[&str]) -> serde_json::Value {
    let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--root")
        .arg(root)
        .arg("--json")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "devmap {args:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "devmap {args:?} did not print JSON ({error}): {}",
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn repo_row<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    report["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["repo"] == name)
        .unwrap_or_else(|| panic!("no row for {name}: {report:#}"))
}

/// A sibling repository outside the host, indexed.
fn sibling(base: &Path) -> PathBuf {
    let sib = base.join("sib");
    index(
        &sib,
        "lib.go",
        "package lib\n\nfunc RunLib() int { return 1 }\n",
    );
    sib
}

#[test]
fn an_untracked_registry_names_repositories_anywhere_and_a_tracked_one_does_not() {
    let base = scratch("tracked");
    let sib = sibling(&base);
    let host = base.join("host");
    std::fs::create_dir_all(&host).unwrap();
    git(&host, &["init", "-q"]);
    let added = devmap(
        &host,
        &["workspace", "add", sib.to_str().unwrap(), "--name", "sib"],
    );
    let registry = PathBuf::from(added["registry"].as_str().unwrap());

    let status = devmap(&host, &["federate", "status"]);
    let row = repo_row(&status, "sib");
    assert_eq!(
        row["healthy"], true,
        "an untracked registry written by `workspace add` is trusted: {status:#}"
    );

    // Committed, the same file is somebody else's manifest.
    git(&host, &["add", "-f", registry.to_str().unwrap()]);
    let status = devmap(&host, &["federate", "status"]);
    let row = repo_row(&status, "sib");
    assert_eq!(row["healthy"], false, "{status:#}");
    let reason = row["degraded_reason"].as_str().unwrap();
    assert!(
        reason.contains("lies outside") && reason.contains("tracked by git"),
        "the refusal says why the registry was not trusted: {reason}"
    );

    // A refused root is not read for anything: not its store, and not the
    // manifests that would say which modules it declares.
    let links = devmap(&host, &["workspace", "links"]);
    let gap = links["coverage_gaps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|gap| gap["repo"] == "sib")
        .unwrap_or_else(|| panic!("the refused repository is not named: {links:#}"));
    assert!(
        gap["reason"]
            .as_str()
            .unwrap()
            .contains("neither its imports nor the modules it declares were examined"),
        "{links:#}"
    );
    assert_eq!(links["root_confinement"]["confined"], true, "{links:#}");

    // The explicit override still opens it, and says so.
    let search = devmap(
        &host,
        &["workspace", "search", "RunLib", "--allow-external-roots"],
    );
    assert_eq!(search["repos_queried"], 1, "{search:#}");
    assert_eq!(search["root_confinement"]["confined"], false, "{search:#}");
    let _ = std::fs::remove_dir_all(&base);
}

/// A check that could not run is never a check that passed: outside a Git
/// repository nothing says the registry is untracked, so it stays confined
/// and the answer says the check could not run.
#[test]
fn a_registry_whose_tracking_cannot_be_checked_stays_confined() {
    let base = scratch("nogit");
    let sib = sibling(&base);
    let host = base.join("host");
    std::fs::create_dir_all(&host).unwrap();
    devmap(
        &host,
        &["workspace", "add", sib.to_str().unwrap(), "--name", "sib"],
    );
    let status = devmap(&host, &["federate", "status"]);
    let row = repo_row(&status, "sib");
    assert_eq!(row["healthy"], false, "{status:#}");
    assert!(
        row["degraded_reason"]
            .as_str()
            .unwrap()
            .contains("could not confirm"),
        "{status:#}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A manifest named with `--workspace` is not the repository's own registry,
/// whatever its tracking: it stays confined to its directory.
#[test]
fn an_explicit_manifest_stays_confined() {
    let base = scratch("explicit");
    let sib = sibling(&base);
    let host = base.join("host");
    std::fs::create_dir_all(&host).unwrap();
    git(&host, &["init", "-q"]);
    let manifest = host.join("elsewhere.json");
    std::fs::write(
        &manifest,
        serde_json::json!({"version": 1, "repos": [{"name": "sib", "root": sib}]}).to_string(),
    )
    .unwrap();
    let status = devmap(
        &host,
        &[
            "federate",
            "status",
            "--workspace",
            manifest.to_str().unwrap(),
        ],
    );
    let row = repo_row(&status, "sib");
    assert_eq!(row["healthy"], false, "{status:#}");
    let _ = std::fs::remove_dir_all(&base);
}

/// `workspace search` opens stores through the same guarded loader as
/// `federate`: a store reached through a symlink is refused and named, not
/// opened.
#[test]
fn a_workspace_search_refuses_a_symlinked_store() {
    let base = scratch("symlink");
    let sib = sibling(&base);
    let host = base.join("host");
    std::fs::create_dir_all(&host).unwrap();
    git(&host, &["init", "-q"]);
    let alias = base.join("alias");
    let alias_db = devmap_extract::paths::store_path(&alias);
    std::fs::create_dir_all(alias_db.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(devmap_extract::paths::store_path(&sib), &alias_db).unwrap();
    devmap(
        &host,
        &["workspace", "add", sib.to_str().unwrap(), "--name", "sib"],
    );
    devmap(
        &host,
        &[
            "workspace",
            "add",
            alias.to_str().unwrap(),
            "--name",
            "alias",
        ],
    );

    let search = devmap(&host, &["workspace", "search", "RunLib"]);
    assert_eq!(search["repos_queried"], 1, "{search:#}");
    let refused = search["unavailable"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["repo"] == "alias")
        .unwrap_or_else(|| panic!("the symlinked store is not named: {search:#}"));
    assert!(
        refused["reason"].as_str().unwrap().contains("symlink"),
        "{search:#}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// `workspace list`, `federate status`, and `federate impact` default to
/// `Freshness::GenerationOnly` (reporting SQLite counts without walking each
/// working tree) and walk the working tree when `--check-freshness` is passed.
#[test]
fn cli_workspace_list_and_federate_default_to_generation_only_and_honor_check_freshness() {
    let base = scratch("check-freshness");
    let sib = sibling(&base);
    let host = base.join("host");
    std::fs::create_dir_all(&host).unwrap();
    git(&host, &["init", "-q"]);
    devmap(
        &host,
        &["workspace", "add", sib.to_str().unwrap(), "--name", "sib"],
    );

    // Edit a tracked source file in `sib` without rebuilding its store.
    std::fs::write(
        sib.join("lib.go"),
        "package sib\n\nfunc RunLib() int { return 999 }\n",
    )
    .unwrap();

    // Default (`Freshness::GenerationOnly`): counts are populated and the
    // unwatched working-tree edit is not flagged as stale.
    let list_fast = devmap(&host, &["workspace", "list"]);
    let list_row = list_fast["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "sib")
        .unwrap();
    assert_eq!(list_row["healthy"], true, "{list_fast:#}");
    assert!(
        list_row["symbols"].as_u64().unwrap_or(0) > 0,
        "GenerationOnly workspace list must still report symbol counts: {list_fast:#}"
    );

    let status_fast = devmap(&host, &["federate", "status"]);
    assert_eq!(
        repo_row(&status_fast, "sib")["healthy"],
        true,
        "{status_fast:#}"
    );
    assert!(
        repo_row(&status_fast, "sib")["symbols"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "GenerationOnly federate status must still report symbol counts: {status_fast:#}"
    );

    let impact_fast = devmap(&host, &["federate", "impact", "RunLib"]);
    assert!(
        impact_fast["repos_degraded"].as_array().unwrap().is_empty(),
        "GenerationOnly federate impact should not walk working tree: {impact_fast:#}"
    );

    // None of the three passes the unwalked tree off as checked.
    for fast in [&list_fast, &status_fast, &impact_fast] {
        assert_eq!(
            fast["source_freshness"]["verified_by_tree_walk"], false,
            "{fast:#}"
        );
        assert!(
            fast["source_freshness"]["reason"]
                .as_str()
                .is_some_and(|why| why.contains("--check-freshness")),
            "{fast:#}"
        );
    }

    // Opt-in `--check-freshness` (`Freshness::WalkTree`): detects the unwatched
    // working-tree edit on all three commands.
    let list_walk = devmap(&host, &["workspace", "list", "--check-freshness"]);
    let list_walk_row = list_walk["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "sib")
        .unwrap();
    assert_eq!(list_walk_row["healthy"], false, "{list_walk:#}");

    let status_walk = devmap(&host, &["federate", "status", "--check-freshness"]);
    assert_eq!(
        repo_row(&status_walk, "sib")["healthy"],
        false,
        "{status_walk:#}"
    );
    assert!(
        status_walk["walk_incomplete"].is_string(),
        "{status_walk:#}"
    );

    let impact_walk = devmap(
        &host,
        &["federate", "impact", "RunLib", "--check-freshness"],
    );
    assert!(
        impact_walk["walk_incomplete"].is_string(),
        "{impact_walk:#}"
    );
    assert!(
        !impact_walk["repos_degraded"].as_array().unwrap().is_empty(),
        "WalkTree federate impact must surface stale working tree: {impact_walk:#}"
    );
    for walked in [&list_walk, &status_walk, &impact_walk] {
        assert!(walked.get("source_freshness").is_none(), "{walked:#}");
    }

    // The human-readable output says the same.
    for (args, disclosed) in [
        (&["workspace", "list"][..], true),
        (&["federate", "status"], true),
        (&["federate", "impact", "RunLib"], true),
        (&["workspace", "list", "--check-freshness"], false),
        (&["federate", "status", "--check-freshness"], false),
        (
            &["federate", "impact", "RunLib", "--check-freshness"],
            false,
        ),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(args)
            .current_dir(&host)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            text.contains("source freshness not verified: "),
            disclosed,
            "{args:?}: {text}"
        );
    }

    // `federate clones` and `federate dead` also default to GenerationOnly,
    // honor `--check-freshness`, and honor `--no-freshness-walk` overriding
    // `--check-freshness` across all four federate subcommands.
    let clones_fast = devmap(&host, &["federate", "clones"]);
    assert!(
        clones_fast["repos_degraded"].as_array().unwrap().is_empty(),
        "GenerationOnly federate clones should not walk working tree: {clones_fast:#}"
    );
    assert_eq!(
        clones_fast["source_freshness"]["verified_by_tree_walk"], false,
        "{clones_fast:#}"
    );

    let dead_fast = devmap(&host, &["federate", "dead"]);
    assert!(
        dead_fast["repos_degraded"].as_array().unwrap().is_empty(),
        "GenerationOnly federate dead should not walk working tree: {dead_fast:#}"
    );
    assert_eq!(
        dead_fast["source_freshness"]["verified_by_tree_walk"], false,
        "{dead_fast:#}"
    );

    let clones_walk = devmap(&host, &["federate", "clones", "--check-freshness"]);
    assert!(
        clones_walk.get("source_freshness").is_none(),
        "{clones_walk:#}"
    );
    assert!(
        !clones_walk["repos_degraded"].as_array().unwrap().is_empty(),
        "WalkTree federate clones must surface stale working tree: {clones_walk:#}"
    );

    let dead_walk = devmap(&host, &["federate", "dead", "--check-freshness"]);
    assert!(dead_walk.get("source_freshness").is_none(), "{dead_walk:#}");
    assert!(
        !dead_walk["repos_degraded"].as_array().unwrap().is_empty(),
        "WalkTree federate dead must surface stale working tree: {dead_walk:#}"
    );

    // Human-readable disclosure line on `federate clones` and `federate dead`.
    for (args, disclosed) in [
        (&["federate", "clones"][..], true),
        (&["federate", "dead"], true),
        (&["federate", "clones", "--check-freshness"], false),
        (&["federate", "dead", "--check-freshness"], false),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(args)
            .current_dir(&host)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            text.contains("source freshness not verified: "),
            disclosed,
            "{args:?}: {text}"
        );
    }

    // Global `--no-freshness-walk` overrides `--check-freshness` across all four
    // `federate` subcommands.
    for args in [
        &[
            "--no-freshness-walk",
            "federate",
            "status",
            "--check-freshness",
        ][..],
        &[
            "--no-freshness-walk",
            "federate",
            "impact",
            "RunLib",
            "--check-freshness",
        ],
        &[
            "--no-freshness-walk",
            "federate",
            "clones",
            "--check-freshness",
        ],
        &[
            "--no-freshness-walk",
            "federate",
            "dead",
            "--check-freshness",
        ],
    ] {
        let doc = devmap(&host, args);
        assert_eq!(
            doc["source_freshness"]["verified_by_tree_walk"], false,
            "--no-freshness-walk must override --check-freshness for {args:?}: {doc:#}"
        );
        assert!(
            doc["repos_degraded"].as_array().unwrap().is_empty(),
            "--no-freshness-walk must suppress tree walk staleness for {args:?}: {doc:#}"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}
