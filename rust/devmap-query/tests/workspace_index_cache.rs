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
    federate_impact_in, federate_impact_in_with_hops, link_candidates, sync_workspace_index,
    workspace_index_path, FederateOptions, FederatedHitKind, Freshness, HonestyCategory,
    OpenedWorkspace, MAX_INTRA_REPO_HOPS, WORKSPACE_INDEX_SCHEMA_VERSION,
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
fn synced_v3_cache_matches_live_transitive_reexport_closure_and_upgrades_v2() {
    let base = scratch("reexport-v3");
    let core = base.join("core-lib");
    let facade = base.join("facade-lib");
    let app = base.join("app-svc");

    build_repo(
        &core,
        &[
            ("package.json", r#"{"name": "core-lib"}"#),
            (
                "src/tax.ts",
                "export function calculateTax(amount: number): number { return amount * 0.1; }\n\
                 export function computeDiscount(amount: number): number { return amount * 0.2; }\n",
            ),
            (
                "src/index.ts",
                "export { calculateTax } from './tax';\nexport * from './tax';\n",
            ),
        ],
    );
    build_repo(
        &facade,
        &[
            ("package.json", r#"{"name": "facade-lib"}"#),
            (
                "src/index.ts",
                "export { calculateTax } from 'core-lib';\n\
                 export { computeDiscount as applyDiscount } from 'core-lib';\n",
            ),
        ],
    );
    build_repo(
        &app,
        &[
            ("package.json", r#"{"name": "app-svc"}"#),
            (
                "src/checkout.ts",
                "import { calculateTax, applyDiscount } from 'facade-lib';\n\
                 export function checkout(n: number): number { return calculateTax(n) + applyDiscount(n); }\n",
            ),
        ],
    );

    let manifest = base.join("workspace.json");
    write_manifest(
        &manifest,
        &[
            ("core-lib", &core),
            ("facade-lib", &facade),
            ("app-svc", &app),
        ],
    );

    let ws = open_ws(&manifest, false);

    // 1. Live scan (no workspace_index.sqlite yet)
    let live_tax = federate_impact_in(&ws, "calculateTax", Some("core-lib"), 200).unwrap();
    let live_disc = federate_impact_in(&ws, "computeDiscount", Some("core-lib"), 200).unwrap();
    assert!(
        live_tax.complete,
        "live tax must be complete: {live_tax:#?}"
    );
    assert!(
        live_disc.complete,
        "live discount must be complete: {live_disc:#?}"
    );
    assert!(
        live_tax.hits.iter().any(|h| h.repo == "app-svc"
            && h.kind == FederatedHitKind::ImportAndCall
            && h.confidence >= 0.85),
        "expected app-svc ImportAndCall via facade re-export: {:?}",
        live_tax.hits
    );

    // 2. Sync cache -> must create schema v3 with local_name, module_specifier, and repo_files
    let sync = sync_workspace_index(&ws).unwrap();
    assert_eq!(sync.repos_synced, 3);
    let cache_path = workspace_index_path(&manifest);
    {
        let conn = rusqlite::Connection::open(&cache_path).unwrap();
        let ver: i32 = conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ver, WORKSPACE_INDEX_SCHEMA_VERSION);
        assert_eq!(ver, 3);

        let reexp_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM reexports WHERE repo_name = 'facade-lib' AND local_name = 'computeDiscount' AND module_specifier = 'core-lib'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            reexp_count, 1,
            "expected renamed reexport with local_name + module_specifier"
        );

        let file_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM repo_files WHERE repo_name = 'core-lib' AND file_path = 'src/tax.ts'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(file_count, 1, "expected core-lib src/tax.ts in repo_files");
    }

    // 3. Cached queries must match live queries identically and report `complete == true`
    let cached_tax = federate_impact_in(&ws, "calculateTax", Some("core-lib"), 200).unwrap();
    let cached_disc = federate_impact_in(&ws, "computeDiscount", Some("core-lib"), 200).unwrap();
    assert!(
        cached_tax.complete,
        "cached tax must be complete (no skipped_reexports): {cached_tax:#?}"
    );
    assert!(
        cached_disc.complete,
        "cached discount must be complete: {cached_disc:#?}"
    );
    assert_eq!(
        serde_json::to_value(&live_tax).unwrap(),
        serde_json::to_value(&cached_tax).unwrap(),
        "cached tax report diverged from live report"
    );
    assert_eq!(
        serde_json::to_value(&live_disc).unwrap(),
        serde_json::to_value(&cached_disc).unwrap(),
        "cached discount report diverged from live report"
    );

    // 4. Downgrade cache to schema v2: query falls back cleanly to live reads without error,
    //    and `sync_workspace_index` upgrades cleanly back to v3.
    {
        let conn = rusqlite::Connection::open(&cache_path).unwrap();
        conn.execute_batch("PRAGMA user_version = 2;").unwrap();
    }
    let fallback_tax = federate_impact_in(&ws, "calculateTax", Some("core-lib"), 200).unwrap();
    assert!(fallback_tax.complete);
    assert_eq!(
        serde_json::to_value(&live_tax).unwrap(),
        serde_json::to_value(&fallback_tax).unwrap(),
    );

    let upgraded = sync_workspace_index(&ws).unwrap();
    assert_eq!(upgraded.repos_synced, 3);
    {
        let conn = rusqlite::Connection::open(&cache_path).unwrap();
        let ver: i32 = conn
            .query_row("PRAGMA user_version;", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ver, 3);
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn polyglot_and_monorepo_manifests_resolve_with_high_confidence_and_report_gaps() {
    let base = scratch("polyglot-providers");

    // 1. JS/TS monorepo (package.json workspaces) + pnpm-workspace.yaml
    let js_mono = base.join("js-mono");
    let pnpm_mono = base.join("pnpm-mono");
    let js_consumer = base.join("js-consumer");

    build_repo(
        &js_mono,
        &[
            (
                "package.json",
                r#"{"name": "js-mono-root", "private": true, "workspaces": ["packages/*"]}"#,
            ),
            (
                "packages/billing/package.json",
                r#"{"name": "@acme/billing"}"#,
            ),
            (
                "packages/billing/src/calc.ts",
                "export function computeSubPkgFee(n: number): number { return n * 2; }\n",
            ),
            ("packages/other/package.json", r#"{"name": "@acme/other"}"#),
            (
                "packages/other/src/index.ts",
                "export function unrelated(): number { return 0; }\n",
            ),
        ],
    );
    build_repo(
        &pnpm_mono,
        &[
            ("pnpm-workspace.yaml", "packages:\n  - 'pkgs/*'\n"),
            ("pkgs/math/package.json", r#"{"name": "@pnpm/math"}"#),
            (
                "pkgs/math/src/add.ts",
                "export function pnpmAdd(a: number, b: number): number { return a + b; }\n",
            ),
        ],
    );
    build_repo(
        &js_consumer,
        &[
            ("package.json", r#"{"name": "js-consumer"}"#),
            (
                "src/use_billing.ts",
                "import { computeSubPkgFee } from '@acme/billing';\n\
                 import { pnpmAdd } from '@pnpm/math';\n\
                 export function run(): number { return computeSubPkgFee(5) + pnpmAdd(1, 2); }\n",
            ),
            (
                "src/wrong_pkg.ts",
                "import { unrelated } from '@acme/other';\n\
                 export function bad(): number { return computeSubPkgFee(1) + unrelated(); }\n",
            ),
        ],
    );

    // 2. Maven (pom.xml)
    let maven_lib = base.join("maven-lib");
    let maven_app = base.join("maven-app");
    build_repo(
        &maven_lib,
        &[
            (
                "pom.xml",
                "<project><groupId>com.acme.billing</groupId><artifactId>billing</artifactId></project>",
            ),
            (
                "src/main/java/com/acme/billing/InvoiceCalc.java",
                "package com.acme.billing;\npublic class InvoiceCalc {\n  public static int computeInvoice(int x) { return x * 2; }\n}\n",
            ),
        ],
    );
    build_repo(
        &maven_app,
        &[(
            "src/main/java/com/app/Runner.java",
            "package com.app;\nimport com.acme.billing.InvoiceCalc;\npublic class Runner {\n  public int run() { return InvoiceCalc.computeInvoice(10); }\n}\n",
        )],
    );

    // 3. Gradle (settings.gradle + build.gradle.kts)
    let gradle_lib = base.join("gradle-lib");
    let gradle_app = base.join("gradle-app");
    build_repo(
        &gradle_lib,
        &[
            ("settings.gradle", "include ':ledger'\n"),
            (
                "ledger/build.gradle.kts",
                "group = \"com.acme.gradlelib\"\nversion = \"1.0.0\"\n",
            ),
            (
                "ledger/src/main/kotlin/com/acme/gradlelib/Ledger.kt",
                "package com.acme.gradlelib\nfun recordLedgerEntry(v: Int): Int = v + 1\n",
            ),
        ],
    );
    build_repo(
        &gradle_app,
        &[(
            "src/main/kotlin/com/app/Main.kt",
            "package com.app\nimport com.acme.gradlelib.recordLedgerEntry\nfun main() { recordLedgerEntry(5) }\n",
        )],
    );

    // 4. C# (.csproj)
    let cs_lib = base.join("cs-lib");
    let cs_app = base.join("cs-app");
    build_repo(
        &cs_lib,
        &[
            (
                "Billing/Billing.csproj",
                "<Project Sdk=\"Microsoft.NET.Sdk\"><PropertyGroup><RootNamespace>Acme.Billing</RootNamespace></PropertyGroup></Project>",
            ),
            (
                "Billing/TaxEngine.cs",
                "namespace Acme.Billing;\npublic class TaxEngine {\n  public static int ComputeDuty(int x) => x * 3;\n}\n",
            ),
        ],
    );
    build_repo(
        &cs_app,
        &[(
            "Program.cs",
            "using Acme.Billing;\npublic class Program {\n  public int Run() => TaxEngine.ComputeDuty(7);\n}\n",
        )],
    );

    // 5. Swift (Package.swift)
    let swift_lib = base.join("swift-lib");
    let swift_app = base.join("swift-app");
    build_repo(
        &swift_lib,
        &[
            (
                "Package.swift",
                "import PackageDescription\nlet package = Package(name: \"CoreKit\", targets: [.target(name: \"CoreKit\")])\n",
            ),
            (
                "Sources/CoreKit/Signer.swift",
                "public func signPayload(_ x: Int) -> Int { return x + 1 }\n",
            ),
        ],
    );
    build_repo(
        &swift_app,
        &[(
            "Sources/App/Main.swift",
            "import CoreKit\nfunc run() -> Int { return signPayload(42) }\n",
        )],
    );

    // 6. C/C++ (CMakeLists.txt + include/ root)
    let cpp_lib = base.join("cpp-lib");
    let cpp_app = base.join("cpp-app");
    build_repo(
        &cpp_lib,
        &[
            (
                "CMakeLists.txt",
                "cmake_minimum_required(VERSION 3.20)\nproject(acmecrypto)\ntarget_include_directories(acmecrypto PUBLIC include)\n",
            ),
            (
                "include/acmecrypto/hash.h",
                "int acme_sha256(int x);\n",
            ),
            (
                "src/hash.cpp",
                "#include \"acmecrypto/hash.h\"\nint acme_sha256(int x) { return x ^ 0x55; }\n",
            ),
        ],
    );
    build_repo(
        &cpp_app,
        &[(
            "src/main.cpp",
            "#include <acmecrypto/hash.h>\nint run() { return acme_sha256(9); }\n",
        )],
    );

    // 7. PHP (composer.json PSR-4)
    let php_lib = base.join("php-lib");
    let php_app = base.join("php-app");
    build_repo(
        &php_lib,
        &[
            (
                "composer.json",
                r#"{"autoload": {"psr-4": {"Acme\\Billing\\": "src/"}}}"#,
            ),
            (
                "src/InvoiceService.php",
                "<?php\nnamespace Acme\\Billing;\nclass InvoiceService {\n  public static function totalCents($n) { return $n * 100; }\n}\n",
            ),
        ],
    );
    build_repo(
        &php_app,
        &[(
            "app.php",
            "<?php\nuse Acme\\Billing\\InvoiceService;\nfunction runBilling() { return InvoiceService::totalCents(5); }\n",
        )],
    );

    let manifest = base.join("workspace.json");
    write_manifest(
        &manifest,
        &[
            ("js-mono", &js_mono),
            ("pnpm-mono", &pnpm_mono),
            ("js-consumer", &js_consumer),
            ("maven-lib", &maven_lib),
            ("maven-app", &maven_app),
            ("gradle-lib", &gradle_lib),
            ("gradle-app", &gradle_app),
            ("cs-lib", &cs_lib),
            ("cs-app", &cs_app),
            ("swift-lib", &swift_lib),
            ("swift-app", &swift_app),
            ("cpp-lib", &cpp_lib),
            ("cpp-app", &cpp_app),
            ("php-lib", &php_lib),
            ("php-app", &php_app),
        ],
    );

    let ws = open_ws(&manifest, false);
    // Sync cache so we also verify cached polyglot provider serialization & prefix queries!
    let sync = sync_workspace_index(&ws).unwrap();
    assert_eq!(sync.repos_synced, 15);

    // JS/TS package.json workspace sub-package (Reach::Subtree)
    let js_report = federate_impact_in(&ws, "computeSubPkgFee", Some("js-mono"), 200).unwrap();
    assert!(
        js_report.hits.iter().any(|h| {
            h.repo == "js-consumer"
                && h.file_path == "src/use_billing.ts"
                && h.kind == FederatedHitKind::ImportAndCall
                && h.confidence >= 0.85
        }),
        "expected >=0.85 hit for @acme/billing sub-package: {:?}",
        js_report.hits
    );
    // Importing @acme/other must NOT reach packages/billing/src/calc.ts at ImportAndCall tier
    assert!(
        !js_report.hits.iter().any(|h| {
            h.repo == "js-consumer"
                && h.file_path == "src/wrong_pkg.ts"
                && h.kind == FederatedHitKind::ImportAndCall
        }),
        "@acme/other must not reach packages/billing subtree: {:?}",
        js_report.hits
    );

    // pnpm-workspace.yaml sub-package
    let pnpm_report = federate_impact_in(&ws, "pnpmAdd", Some("pnpm-mono"), 200).unwrap();
    assert!(
        pnpm_report.hits.iter().any(|h| {
            h.repo == "js-consumer"
                && h.kind == FederatedHitKind::ImportAndCall
                && h.confidence >= 0.85
        }),
        "expected >=0.85 hit for pnpm workspace package: {:?}",
        pnpm_report.hits
    );

    // Maven pom.xml
    let maven_report = federate_impact_in(&ws, "computeInvoice", Some("maven-lib"), 200).unwrap();
    assert!(
        maven_report
            .hits
            .iter()
            .any(|h| h.repo == "maven-app" && h.confidence >= 0.85),
        "expected >=0.85 hit for Maven pom.xml: {:?}",
        maven_report.hits
    );

    // Gradle build.gradle.kts + settings.gradle
    let gradle_report =
        federate_impact_in(&ws, "recordLedgerEntry", Some("gradle-lib"), 200).unwrap();
    assert!(
        gradle_report
            .hits
            .iter()
            .any(|h| h.repo == "gradle-app" && h.confidence >= 0.85),
        "expected >=0.85 hit for Gradle manifest: {:?}",
        gradle_report.hits
    );

    // C# .csproj
    let cs_report = federate_impact_in(&ws, "ComputeDuty", Some("cs-lib"), 200).unwrap();
    assert!(
        cs_report
            .hits
            .iter()
            .any(|h| h.repo == "cs-app" && h.confidence >= 0.85),
        "expected >=0.85 hit for C# .csproj: {:?}",
        cs_report.hits
    );

    // Swift Package.swift
    let swift_report = federate_impact_in(&ws, "signPayload", Some("swift-lib"), 200).unwrap();
    assert!(
        swift_report
            .hits
            .iter()
            .any(|h| h.repo == "swift-app" && h.confidence >= 0.85),
        "expected >=0.85 hit for Swift Package.swift: {:?}",
        swift_report.hits
    );

    // C/C++ CMakeLists.txt + include/
    let cpp_report = federate_impact_in(&ws, "acme_sha256", Some("cpp-lib"), 200).unwrap();
    assert!(
        cpp_report
            .hits
            .iter()
            .any(|h| h.repo == "cpp-app" && h.confidence >= 0.85),
        "expected >=0.85 hit for C/C++ CMakeLists.txt + include/: {:?}",
        cpp_report.hits
    );

    // PHP composer.json PSR-4
    let php_report = federate_impact_in(&ws, "totalCents", Some("php-lib"), 200).unwrap();
    assert!(
        php_report
            .hits
            .iter()
            .any(|h| h.repo == "php-app" && h.confidence >= 0.85),
        "expected >=0.85 hit for PHP composer.json: {:?}",
        php_report.hits
    );

    // Malformed manifests must emit HonestyCategory::ManifestGap warnings
    let broken = base.join("broken-manifests");
    build_repo(
        &broken,
        &[
            ("pom.xml", "<project><groupId>unclosed</project>"),
            ("build.gradle.kts", "group = \"unterminated\n"),
            ("CMakeLists.txt", "project(broken_unclosed\n"),
            ("pnpm-workspace.yaml", "not_packages: 123\n"),
            ("Bad.csproj", "<Project><PropertyGroup></Project>"),
            ("composer.json", "{ invalid json"),
            ("lib.go", "package broken\nfunc BrokenDummy() {}\n"),
        ],
    );
    let broken_manifest = base.join("broken_workspace.json");
    write_manifest(&broken_manifest, &[("broken", &broken)]);
    let broken_ws = open_ws(&broken_manifest, false);
    let broken_report = federate_impact_in(&broken_ws, "BrokenDummy", None, 200).unwrap();
    let manifest_gaps: Vec<&str> = broken_report
        .honesty
        .caveats
        .iter()
        .filter(|c| c.category() == HonestyCategory::ManifestGap)
        .map(|c| c.message())
        .collect();
    assert!(
        !broken_report.complete,
        "malformed manifests must mark report incomplete"
    );
    for expected in [
        "pom.xml",
        "build.gradle.kts",
        "CMakeLists.txt",
        "pnpm-workspace.yaml",
        "Bad.csproj",
        "composer.json",
    ] {
        assert!(
            manifest_gaps.iter().any(|msg| msg.contains(expected)),
            "expected ManifestGap mentioning `{expected}`, got: {manifest_gaps:#?}"
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn opt_in_intra_repo_caller_expansion_respects_hop_limit_and_reports_truncation() {
    let base = scratch("intra-repo-expansion");
    let lib = base.join("rate-lib");
    let svc = base.join("order-svc");

    build_repo(
        &lib,
        &[
            (
                "package.json",
                r#"{"name": "rate-lib", "version": "1.0.0"}"#,
            ),
            (
                "src/index.ts",
                "export function computeRate(): number { return 42; }\n",
            ),
        ],
    );
    build_repo(
        &svc,
        &[
            ("package.json", r#"{"name": "order-svc", "version": "1.0.0"}"#),
            (
                "src/wrapper.ts",
                "import { computeRate } from \"rate-lib\";\nexport function computeWrapper(): number { return computeRate(); }\n",
            ),
            (
                "src/service.ts",
                "import { computeWrapper } from \"./wrapper\";\nexport function processOrder(): number { return computeWrapper(); }\n",
            ),
            (
                "src/handler.ts",
                "import { processOrder } from \"./service\";\nexport function handleHTTP(): number { return processOrder(); }\n",
            ),
            (
                "src/main.ts",
                "import { handleHTTP } from \"./handler\";\nexport function entryMain(): number { return handleHTTP(); }\n",
            ),
        ],
    );

    let manifest = base.join("workspace.json");
    write_manifest(&manifest, &[("rate-lib", &lib), ("order-svc", &svc)]);
    let ws = open_ws(&manifest, false);
    let sync = sync_workspace_index(&ws).unwrap();
    assert_eq!(sync.repos_synced, 2);

    // 1. Default (hop 0): backward-compatible output with no IntraRepoCaller hits and no hop_depth key
    let hop0 = federate_impact_in(&ws, "computeRate", Some("rate-lib"), 200).unwrap();
    assert!(hop0.complete, "hop0 must be complete: {hop0:#?}");
    assert!(hop0
        .hits
        .iter()
        .all(|h| h.kind != FederatedHitKind::IntraRepoCaller && h.hop_depth.is_none()));
    let hop0_json = serde_json::to_value(&hop0).unwrap();
    for hit in hop0_json["hits"].as_array().unwrap() {
        assert!(
            hit.get("hop_depth").is_none(),
            "hop_depth must be omitted in JSON when hop=0: {hit}"
        );
    }

    // 2. Opt-in hop 1: discovers processOrder (hop 1), stops before handleHTTP,
    //    and records HonestyCategory::NodeLimit because deeper callers exist.
    let hop1 = federate_impact_in_with_hops(&ws, "computeRate", Some("rate-lib"), 200, 1).unwrap();
    let hop1_callers: Vec<_> = hop1
        .hits
        .iter()
        .filter(|h| h.kind == FederatedHitKind::IntraRepoCaller)
        .collect();
    assert_eq!(
        hop1_callers.len(),
        1,
        "expected exactly 1 hop-1 caller, got: {hop1_callers:#?}"
    );
    assert_eq!(hop1_callers[0].hop_depth, Some(1));
    assert!(
        hop1_callers[0]
            .enclosing_symbol
            .as_deref()
            .is_some_and(|s| s.ends_with("processOrder")),
        "expected processOrder at hop 1: {:?}",
        hop1_callers[0]
    );
    assert!(
        !hop1.complete && hop1.walk_incomplete,
        "hop1 truncation must mark walk_incomplete"
    );
    assert!(
        hop1.honesty
            .caveats
            .iter()
            .any(|c| c.category() == HonestyCategory::NodeLimit),
        "expected NodeLimit caveat on hop-1 truncation: {:?}",
        hop1.honesty.caveats
    );

    // 3. Opt-in hop 3: discovers full chain (processOrder hop 1, handleHTTP hop 2, entryMain hop 3)
    //    and reports `complete == true` because no further callers exist.
    let hop3 = federate_impact_in_with_hops(&ws, "computeRate", Some("rate-lib"), 200, 3).unwrap();
    let hop3_callers: Vec<_> = hop3
        .hits
        .iter()
        .filter(|h| h.kind == FederatedHitKind::IntraRepoCaller)
        .collect();
    assert_eq!(
        hop3_callers.len(),
        3,
        "expected 3 transitive callers across 3 hops: {hop3_callers:#?}"
    );
    assert!(hop3_callers.iter().any(|h| h.hop_depth == Some(1)
        && h.enclosing_symbol
            .as_deref()
            .is_some_and(|s| s.ends_with("processOrder"))));
    assert!(hop3_callers.iter().any(|h| h.hop_depth == Some(2)
        && h.enclosing_symbol
            .as_deref()
            .is_some_and(|s| s.ends_with("handleHTTP"))));
    assert!(hop3_callers.iter().any(|h| h.hop_depth == Some(3)
        && h.enclosing_symbol
            .as_deref()
            .is_some_and(|s| s.ends_with("entryMain"))));
    assert!(
        hop3.complete && hop3.honesty.is_empty(),
        "full 3-hop chain should terminate cleanly without caveats: {hop3:#?}"
    );

    // 4. Requesting above MAX_INTRA_REPO_HOPS clamps and records NodeLimit caveat.
    let over_max = federate_impact_in_with_hops(
        &ws,
        "computeRate",
        Some("rate-lib"),
        200,
        MAX_INTRA_REPO_HOPS + 2,
    )
    .unwrap();
    assert!(
        over_max
            .honesty
            .caveats
            .iter()
            .any(|c| c.category() == HonestyCategory::NodeLimit && c.message().contains("clamped")),
        "expected NodeLimit clamp caveat: {:?}",
        over_max.honesty.caveats
    );

    let _ = std::fs::remove_dir_all(&base);
}
