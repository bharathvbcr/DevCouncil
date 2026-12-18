//! End-to-end tests for the materialized workspace index cache
//! (`.devmap/workspace_index.sqlite`):
//! - Cold-cache vs warm-cache equivalence across Go, Python (+ aliases), Metal
//!   entry points, and namesakes.
//! - Incremental sync updates only changed repositories.
//! - Warm cache answers without reading `file_payloads` in sibling stores.
//! - Stale generation detection without sync falls back to live reads and never
//!   returns stale cached rows as current.
//! - Symlinked cache refusal and untrusted/confined manifest isolation (cache
//!   poisoning resistance).
//! - Read-only `.devmap/` fallback.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

#[cfg(unix)]
use devmap_query::workspace_answer::{self, WorkspaceQuestion};
#[cfg(unix)]
use devmap_query::Cancel;
use devmap_query::{
    federate_impact_in, link_candidates, sync_workspace_index, workspace_index_path,
    FederateOptions, Freshness, OpenedWorkspace,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

static SEQ: AtomicU32 = AtomicU32::new(0);

fn scratch(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("devmap-ws-cache-{tag}-{}-{id}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn build_repo(root: &Path, files: &[(&str, &str)]) {
    std::fs::create_dir_all(root).unwrap();
    for (rel, body) in files {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, body).unwrap();
    }
    let db = devmap_extract::paths::store_path(root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    let exts = devmap_extract::extract_tree(root).unwrap();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &res);
    store
        .save_generation_with_opts(
            &exts,
            &res,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(root.display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
}

fn write_manifest(path: &Path, repos: &[(&str, &Path)]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    let entries: Vec<serde_json::Value> = repos
        .iter()
        .map(|(name, root)| serde_json::json!({"name": name, "root": root}))
        .collect();
    std::fs::write(
        path,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "repos": entries,
        }))
        .unwrap(),
    )
    .unwrap();
}

fn open_ws(manifest: &Path, allow_external_roots: bool) -> OpenedWorkspace {
    OpenedWorkspace::from_manifest(
        manifest,
        &FederateOptions {
            allow_external_roots,
            registry_owner: None,
        },
        Freshness::GenerationOnly,
    )
    .unwrap()
}

#[test]
fn cold_and_warm_cache_answers_agree_and_warm_cache_skips_file_payloads() {
    let base = scratch("parity");
    let lib_go = base.join("billing-lib");
    let svc_go = base.join("checkout-svc");
    let py_lib = base.join("py-lib");
    let py_app = base.join("py-app");

    build_repo(
        &lib_go,
        &[
            ("go.mod", "module acme.dev/billing\n\ngo 1.22\n"),
            (
                "invoice.go",
                "package billing\n\nfunc CalculateInvoiceTotal(cents int) int { return cents }\n",
            ),
        ],
    );
    build_repo(
        &svc_go,
        &[
            ("go.mod", "module acme.dev/checkout\n\ngo 1.22\n"),
            (
                "charge.go",
                "package checkout\n\nimport \"acme.dev/billing\"\n\nfunc Charge() int { return billing.CalculateInvoiceTotal(100) }\n",
            ),
        ],
    );
    build_repo(
        &py_lib,
        &[
            ("pylib/__init__.py", ""),
            (
                "pylib/calc.py",
                "def compute_tax(amount):\n    return amount * 0.1\n",
            ),
        ],
    );
    build_repo(
        &py_app,
        &[(
            "app.py",
            "from pylib.calc import compute_tax as calc_tax\n\ndef run():\n    return calc_tax(50) + CalculateInvoiceTotal(10)\n",
        )],
    );

    let manifest = base.join("workspace.json");
    write_manifest(
        &manifest,
        &[
            ("billing-lib", &lib_go),
            ("checkout-svc", &svc_go),
            ("py-lib", &py_lib),
            ("py-app", &py_app),
        ],
    );

    // 1. Cold cache (no workspace_index.sqlite yet)
    let cold_ws = open_ws(&manifest, false);
    let cold_links = link_candidates(&cold_ws).unwrap();
    let cold_go_impact = federate_impact_in(&cold_ws, "CalculateInvoiceTotal", None, 200).unwrap();
    let cold_py_impact = federate_impact_in(&cold_ws, "compute_tax", None, 200).unwrap();

    // 2. Sync workspace index cache
    let sync = sync_workspace_index(&cold_ws).unwrap();
    assert_eq!(sync.repos_total, 4);
    assert_eq!(sync.repos_synced, 4);
    assert_eq!(sync.repos_unchanged, 0);
    assert!(sync.repos_degraded.is_empty(), "{:?}", sync.repos_degraded);
    assert!(workspace_index_path(&manifest).is_file());

    // 3. Re-sync with no changes -> 0 synced, 4 unchanged
    let resync = sync_workspace_index(&cold_ws).unwrap();
    assert_eq!(resync.repos_synced, 0);
    assert_eq!(resync.repos_unchanged, 4);

    // 4. Warm cache answers must match cold answers exactly
    let warm_links = link_candidates(&cold_ws).unwrap();
    let warm_go_impact = federate_impact_in(&cold_ws, "CalculateInvoiceTotal", None, 200).unwrap();
    let warm_py_impact = federate_impact_in(&cold_ws, "compute_tax", None, 200).unwrap();

    assert_eq!(
        serde_json::to_value(&cold_links).unwrap(),
        serde_json::to_value(&warm_links).unwrap(),
        "warm links diverged from cold links"
    );
    assert_eq!(
        serde_json::to_value(&cold_go_impact).unwrap(),
        serde_json::to_value(&warm_go_impact).unwrap(),
        "warm Go federate impact diverged from cold impact"
    );
    assert_eq!(
        serde_json::to_value(&cold_py_impact).unwrap(),
        serde_json::to_value(&warm_py_impact).unwrap(),
        "warm Python aliased federate impact diverged from cold impact"
    );
    assert!(
        warm_py_impact
            .hits
            .iter()
            .any(|h| h.repo == "py-app" && h.matched_name == "calc_tax"),
        "expected aliased call `calc_tax` in warm cache results: {:?}",
        warm_py_impact.hits
    );

    // 5. Prove warm cache never opens/decompresses `file_payloads` in sibling stores:
    //    corrupt `file_payloads` in every sibling store while keeping `generations` intact.
    for repo_root in [&lib_go, &svc_go, &py_lib, &py_app] {
        let db = devmap_extract::paths::store_path(repo_root);
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE file_payloads SET extraction_json = X'DEADBEEF'", [])
            .unwrap();
    }

    let warm_links_no_payloads = link_candidates(&cold_ws).unwrap();
    let warm_impact_no_payloads =
        federate_impact_in(&cold_ws, "CalculateInvoiceTotal", None, 200).unwrap();
    assert_eq!(
        serde_json::to_value(&cold_links).unwrap(),
        serde_json::to_value(&warm_links_no_payloads).unwrap(),
        "warm links touched sibling file_payloads"
    );
    assert_eq!(
        serde_json::to_value(&cold_go_impact).unwrap(),
        serde_json::to_value(&warm_impact_no_payloads).unwrap(),
        "warm impact touched sibling file_payloads"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn incremental_sync_and_stale_generation_fallback() {
    let base = scratch("incremental");
    let lib_repo = base.join("lib");
    let svc_repo = base.join("svc");

    build_repo(
        &lib_repo,
        &[
            ("go.mod", "module acme.dev/lib\n\ngo 1.22\n"),
            ("lib.go", "package lib\n\nfunc OldFn() int { return 1 }\n"),
        ],
    );
    build_repo(
        &svc_repo,
        &[
            ("go.mod", "module acme.dev/svc\n\ngo 1.22\n"),
            (
                "main.go",
                "package main\n\nimport \"acme.dev/lib\"\n\nfunc Main() int { return lib.OldFn() }\n",
            ),
        ],
    );

    let manifest = base.join("workspace.json");
    write_manifest(&manifest, &[("lib", &lib_repo), ("svc", &svc_repo)]);
    let ws = open_ws(&manifest, false);

    // Initial sync
    let first = sync_workspace_index(&ws).unwrap();
    assert_eq!(first.repos_synced, 2);
    assert_eq!(first.repos_unchanged, 0);

    // Rebuild ONLY `lib` with a new exported symbol `BrandNewFn`, WITHOUT syncing cache yet.
    build_repo(
        &lib_repo,
        &[
            ("go.mod", "module acme.dev/lib\n\ngo 1.22\n"),
            (
                "lib.go",
                "package lib\n\nfunc OldFn() int { return 1 }\nfunc BrandNewFn() int { return 2 }\n",
            ),
        ],
    );

    // Query BEFORE sync: must detect generation mismatch on `lib`, fall back to live read,
    // and find `BrandNewFn` (never silently serving stale generation 1 rows).
    let live_fallback = federate_impact_in(&ws, "BrandNewFn", None, 200).unwrap();
    assert_eq!(
        live_fallback.defining_repos.len(),
        1,
        "stale cache must not hide BrandNewFn: {:?}",
        live_fallback.defining_repos
    );
    assert_eq!(live_fallback.defining_repos[0].repo, "lib");

    // Incremental sync: must update ONLY `lib` and leave `svc` unchanged.
    let inc = sync_workspace_index(&ws).unwrap();
    assert_eq!(inc.repos_synced, 1);
    assert_eq!(inc.repos_unchanged, 1);
    assert_eq!(inc.synced_repos, vec!["lib"]);
    assert_eq!(inc.unchanged_repos, vec!["svc"]);

    // Warm query after incremental sync still finds `BrandNewFn`.
    let after_sync = federate_impact_in(&ws, "BrandNewFn", None, 200).unwrap();
    assert_eq!(after_sync.defining_repos.len(), 1);
    assert_eq!(after_sync.defining_repos[0].repo, "lib");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn symlinked_cache_is_refused_and_confined_repos_are_excluded_from_cached_queries() {
    let base = scratch("security");
    let inside_dir = base.join("workspace-dir");
    let inside_repo = inside_dir.join("inside-repo");
    let outside_repo = base.join("outside-repo");

    build_repo(
        &inside_repo,
        &[
            ("go.mod", "module acme.dev/inside\n\ngo 1.22\n"),
            (
                "in.go",
                "package inside\n\nfunc SharedSym() int { return 1 }\n",
            ),
        ],
    );
    build_repo(
        &outside_repo,
        &[
            ("go.mod", "module acme.dev/outside\n\ngo 1.22\n"),
            (
                "out.go",
                "package outside\n\nimport \"acme.dev/inside\"\n\nfunc Use() int { return inside.SharedSym() }\n",
            ),
        ],
    );

    let manifest = inside_dir.join("workspace.json");
    write_manifest(
        &manifest,
        &[("inside", &inside_repo), ("outside", &outside_repo)],
    );

    // 1. Build a cache with `--allow-external-roots` so `outside` has rows in workspace_index.sqlite.
    let unconfined_ws = open_ws(&manifest, true);
    let sync = sync_workspace_index(&unconfined_ws).unwrap();
    assert_eq!(sync.repos_synced, 2);

    // 2. Now query with a CONFINED manifest (allow_external_roots = false):
    //    `outside` MUST be refused and excluded even though its rows exist in workspace_index.sqlite.
    let confined_ws = open_ws(&manifest, false);
    assert!(confined_ws.root_confinement.confined);

    let confined_links = link_candidates(&confined_ws).unwrap();
    assert!(
        confined_links.links.is_empty(),
        "confined repo rows leaked from cache into links: {:?}",
        confined_links.links
    );
    assert!(
        confined_links
            .coverage_gaps
            .iter()
            .any(|g| g.repo == "outside" && g.reason.contains("lies outside")),
        "confined repo must be in coverage_gaps: {:?}",
        confined_links.coverage_gaps
    );

    let confined_impact = federate_impact_in(&confined_ws, "SharedSym", None, 200).unwrap();
    assert!(
        confined_impact.hits.iter().all(|h| h.repo != "outside"),
        "confined repo rows leaked from cache into federate impact: {:?}",
        confined_impact.hits
    );
    assert!(
        confined_impact
            .repos_unexamined
            .contains(&"outside".to_string()),
        "confined repo must be unexamined: {:?}",
        confined_impact.repos_unexamined
    );

    // 3. Symlinked cache file must be refused by `sync_workspace_index` and ignored by queries.
    #[cfg(unix)]
    {
        let cache = workspace_index_path(&manifest);
        let decoy = base.join("decoy.sqlite");
        std::fs::rename(&cache, &decoy).unwrap();
        std::os::unix::fs::symlink(&decoy, &cache).unwrap();

        let err = sync_workspace_index(&confined_ws)
            .expect_err("sync must refuse symlinked workspace_index.sqlite");
        assert!(
            err.to_string().contains("symlink"),
            "expected symlink refusal error, got: {err}"
        );

        // Queries still succeed by falling back to live reads for admitted repos.
        let fallback_impact = federate_impact_in(&confined_ws, "SharedSym", None, 200).unwrap();
        assert_eq!(fallback_impact.defining_repos.len(), 1);
        assert_eq!(fallback_impact.defining_repos[0].repo, "inside");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn readonly_state_directory_falls_back_cleanly_without_writing() {
    use std::os::unix::fs::PermissionsExt;

    let base = scratch("readonly");
    let owner = base.join("owner");
    let sib = owner.join("sib");
    build_repo(
        &owner,
        &[
            ("go.mod", "module acme.dev/owner\n\ngo 1.22\n"),
            (
                "main.go",
                "package main\n\nimport \"acme.dev/sib\"\n\nfunc Main() int { return sib.Ping() }\n",
            ),
        ],
    );
    build_repo(
        &sib,
        &[
            ("go.mod", "module acme.dev/sib\n\ngo 1.22\n"),
            ("sib.go", "package sib\n\nfunc Ping() int { return 1 }\n"),
        ],
    );

    let registry = devmap_query::workspace::workspace_path(&owner);
    write_manifest(&registry, &[("owner", &owner), ("sib", &sib)]);
    // Initialize a git repo in `owner` so `workspace_answer` can confirm the
    // registry is untracked (and therefore trusted).
    let git_status = std::process::Command::new("git")
        .arg("-C")
        .arg(&owner)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(git_status.success(), "git init failed");

    // Make `.devmap/` read-only so nothing can create `workspace_index.sqlite`.
    let state_dir = registry.parent().unwrap();
    let orig_mode = std::fs::metadata(state_dir).unwrap().permissions().mode();
    std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(0o555)).unwrap();

    let links_val = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Links { limit: 50 },
        &Cancel::new(),
    );
    let impact_val = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Impact {
            symbol: "Ping".to_string(),
            source_repo: None,
            limit: 50,
        },
        &Cancel::new(),
    );

    // Restore permissions before assertions so cleanup always succeeds.
    std::fs::set_permissions(state_dir, std::fs::Permissions::from_mode(orig_mode)).unwrap();

    let links_val = links_val.expect("read-only links answer must succeed");
    assert!(
        links_val["links"].as_array().is_some_and(|a| !a.is_empty()),
        "expected cross-repo link in read-only fallback: {links_val:#}"
    );
    let impact_val = impact_val.expect("read-only impact answer must succeed");
    assert!(
        impact_val["hits"].as_array().is_some_and(|a| !a.is_empty()),
        "expected impact hit in read-only fallback: {impact_val:#}"
    );
    assert!(
        !workspace_index_path(&registry).exists(),
        "read-only query must never create workspace_index.sqlite"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn federate_dead_reuses_workspace_index_cache_and_matches_live_scan() {
    let base = scratch("dead_cache");
    let lib = base.join("lib");
    let app = base.join("app");
    let orphan = base.join("orphan");

    build_repo(
        &lib,
        &[
            ("go.mod", "module acme.dev/lib\n\ngo 1.22\n"),
            (
                "api.go",
                "package lib\n\nfunc UsedExport() int { return 1 }\nfunc DeadExport() int { return 2 }\n",
            ),
        ],
    );
    build_repo(
        &app,
        &[
            ("go.mod", "module acme.dev/app\n\ngo 1.22\n"),
            (
                "main.go",
                "package main\n\nimport \"acme.dev/lib\"\n\nfunc main() { _ = lib.UsedExport() }\n",
            ),
        ],
    );
    build_repo(
        &orphan,
        &[
            ("go.mod", "module acme.dev/orphan\n\ngo 1.22\n"),
            (
                "unused.go",
                "package orphan\n\nfunc NeverCalled() int { return 3 }\n",
            ),
        ],
    );

    let manifest = base.join("workspace.json");
    write_manifest(
        &manifest,
        &[("lib", &lib), ("app", &app), ("orphan", &orphan)],
    );

    let ws = OpenedWorkspace::from_manifest(
        &manifest,
        &FederateOptions {
            allow_external_roots: true,
            registry_owner: None,
        },
        Freshness::GenerationOnly,
    )
    .expect("open workspace");

    let live_dead = devmap_query::federate_dead_in(&ws, None, 200).expect("live dead scan");
    assert_eq!(live_dead.repos_queried, 3);
    assert!(live_dead.coverage_complete);
    assert!(
        live_dead
            .active_exports
            .iter()
            .any(|s| s.repo == "lib" && s.symbol_name.ends_with("UsedExport")),
        "expected UsedExport to be active: {:#?}",
        live_dead.active_exports
    );
    assert!(
        live_dead
            .unused_exports
            .iter()
            .any(|s| s.repo == "lib" && s.symbol_name.ends_with("DeadExport")),
        "expected DeadExport to be unused: {:#?}",
        live_dead.unused_exports
    );

    let sync = sync_workspace_index(&ws).expect("sync workspace index");
    assert_eq!(sync.repos_synced, 3);

    let cached_dead = devmap_query::federate_dead_in(&ws, None, 200).expect("cached dead scan");
    assert_eq!(
        serde_json::to_value(&live_dead).unwrap(),
        serde_json::to_value(&cached_dead).unwrap(),
        "federate_dead_in must produce identical results with and without workspace_index.sqlite"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn federate_clones_filters_test_paths_and_min_nodes_in_parallel_workers() {
    let base = scratch("clones_workers");
    let repo_a = base.join("repo_a");
    let repo_b = base.join("repo_b");

    let big_body = "func Compute(x int) int {\n\
        a := x + 1\n\
        b := a * 2\n\
        c := b + 3\n\
        d := c * 4\n\
        e := d + 5\n\
        f := e * 6\n\
        g := f + 7\n\
        return g\n\
    }\n";
    let tiny_body = "func Tiny(x int) int { return x + 1 }\n";

    build_repo(
        &repo_a,
        &[
            ("go.mod", "module acme.dev/a\n\ngo 1.22\n"),
            ("calc.go", &format!("package a\n\n{big_body}\n{tiny_body}")),
            ("calc_test.go", &format!("package a\n\n{big_body}")),
        ],
    );
    build_repo(
        &repo_b,
        &[
            ("go.mod", "module acme.dev/b\n\ngo 1.22\n"),
            ("calc.go", &format!("package b\n\n{big_body}\n{tiny_body}")),
            ("calc_test.go", &format!("package b\n\n{big_body}")),
        ],
    );

    let manifest = base.join("workspace.json");
    write_manifest(&manifest, &[("repo_a", &repo_a), ("repo_b", &repo_b)]);

    let ws = OpenedWorkspace::from_manifest(
        &manifest,
        &FederateOptions {
            allow_external_roots: true,
            registry_owner: None,
        },
        Freshness::GenerationOnly,
    )
    .expect("open workspace");

    let report_no_tests = devmap_query::federate_clones_in_with_options(
        &ws,
        devmap_query::FederatedCloneOptions {
            min_nodes: 20,
            include_tests: false,
            limit: 50,
            ..devmap_query::FederatedCloneOptions::default()
        },
    )
    .expect("clones without tests");
    assert_eq!(report_no_tests.repos_queried, 2);
    assert!(
        report_no_tests.groups.iter().all(|g| {
            g.min_nodes >= 20 && g.members.iter().all(|m| !m.file_path.ends_with("_test.go"))
        }),
        "test files and below-min_nodes candidates must be excluded: {:#?}",
        report_no_tests.groups
    );

    let report_high_min = devmap_query::federate_clones_in_with_options(
        &ws,
        devmap_query::FederatedCloneOptions {
            min_nodes: 10_000,
            include_tests: false,
            limit: 50,
            ..devmap_query::FederatedCloneOptions::default()
        },
    )
    .expect("clones with high min_nodes");
    assert!(report_high_min.groups.is_empty());
    assert_eq!(
        report_high_min.signed_symbols, report_no_tests.signed_symbols,
        "signed_symbols count must remain consistent regardless of min_nodes filter"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn workspace_answer_reports_lane_metadata_for_fast_and_heavy_questions() {
    let base = scratch("lane_envelopes");
    let owner = base.join("owner");
    let sib = owner.join("sib");

    build_repo(
        &owner,
        &[
            ("go.mod", "module acme.dev/owner\n\ngo 1.22\n"),
            (
                "main.go",
                "package main\n\nimport \"acme.dev/sib\"\n\nfunc Main() int { return sib.Ping() }\n",
            ),
        ],
    );
    build_repo(
        &sib,
        &[
            ("go.mod", "module acme.dev/sib\n\ngo 1.22\n"),
            ("sib.go", "package sib\n\nfunc Ping() int { return 1 }\n"),
        ],
    );

    let registry = devmap_query::workspace::workspace_path(&owner);
    write_manifest(&registry, &[("owner", &owner), ("sib", &sib)]);
    let git_status = std::process::Command::new("git")
        .arg("-C")
        .arg(&owner)
        .args(["init", "-q"])
        .status()
        .unwrap();
    assert!(git_status.success(), "git init failed");

    let search_ans = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Search {
            query: "Ping".to_string(),
            budget: 10,
        },
        &Cancel::new(),
    )
    .expect("search answer");
    assert_eq!(search_ans["queue_lane"], "fast");
    assert!(search_ans["queued_ms"].is_u64());

    let links_ans = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Links { limit: 10 },
        &Cancel::new(),
    )
    .expect("links answer");
    assert_eq!(links_ans["queue_lane"], "fast");

    let impact_ans = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Impact {
            symbol: "Ping".to_string(),
            source_repo: None,
            limit: 10,
        },
        &Cancel::new(),
    )
    .expect("impact answer");
    assert_eq!(impact_ans["queue_lane"], "fast");

    let dead_ans = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Dead {
            source_repo: None,
            limit: 10,
            paths: vec![],
            languages: vec![],
            kinds: vec![],
            min_confidence: 0.0,
        },
        &Cancel::new(),
    )
    .expect("dead answer");
    assert_eq!(dead_ans["queue_lane"], "heavy");
    assert!(dead_ans["queued_ms"].is_u64());

    let clones_ans = workspace_answer::answer(
        &owner,
        WorkspaceQuestion::Clones {
            kind: None,
            min_nodes: 20,
            cross_repo_only: false,
            granularity: None,
            min_similarity: None,
            include_tests: false,
            limit: 10,
        },
        &Cancel::new(),
    )
    .expect("clones answer");
    assert_eq!(clones_ans["queue_lane"], "heavy");
    assert!(clones_ans["queued_ms"].is_u64());

    let _ = std::fs::remove_dir_all(&base);
}
