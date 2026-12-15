use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_query::architecture::{build_architecture_report, ArchitectureQuery};
use devmap_query::cancel::Cancel;
use devmap_query::stacked::{provision_stacked_worktree, StackedStore};
use devmap_resolve::Resolver;
use devmap_serve::ArchitectureCache;
use devmap_store::{GenerationWriteOpts, Store};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn scratch_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "devmap-arch-cache-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

fn run_git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_files(store: &Store, files: &[(&str, &str)], head: Option<&str>) -> u32 {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, src)| extract_file(path, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver
        .resolve_all(&extractions)
        .expect("resolve extractions");
    let analysis = analyze(&extractions, &resolution);
    match head {
        Some(head) => store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                GenerationWriteOpts::default(),
                head,
            )
            .expect("save generation with head"),
        None => store
            .save_generation(&extractions, &resolution, &analysis)
            .expect("save generation"),
    }
}

#[test]
fn architecture_cache_hits_and_invalidates_on_generation_commit() {
    let dir = scratch_dir("generation");
    let db_path = dir.join("graph.sqlite");
    let store = Store::open(&db_path).expect("open store");
    commit_files(
        &store,
        &[
            (
                "src/api/routes.ts",
                "import { getUser } from '../services/user_service';\nexport function handle() { return getUser(); }\n",
            ),
            (
                "src/services/user_service.ts",
                "export function getUser() { return 1; }\n",
            ),
        ],
        None,
    );

    let cache = ArchitectureCache::new();
    let cancel = Cancel::new();

    // 1. Cold miss.
    let p1 = cache
        .get_or_load(&store, None, &cancel)
        .expect("cold load")
        .expect("generation exists");
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), 0);
    assert_eq!(p1.generation_id, 1);

    // 2. Repeated queries hit cache even when caller applies different filters.
    let p2 = cache
        .get_or_load(&store, None, &cancel)
        .expect("cached load")
        .expect("generation exists");
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), 1);
    assert!(std::sync::Arc::ptr_eq(&p1, &p2));

    let filtered = build_architecture_report(
        (*p2).clone(),
        &ArchitectureQuery {
            subsystem: None,
            layer: Some("api".to_string()),
            depth: None,
            budget: 2000,
        },
    );
    assert_eq!(filtered.total, 1);
    assert_eq!(filtered.subsystems[0].subsystem_id, "src/api");

    // 3. Committing a new generation invalidates the cache.
    commit_files(
        &store,
        &[
            (
                "src/api/routes.ts",
                "import { getUser } from '../services/user_service';\nexport function handle() { return getUser(); }\n",
            ),
            (
                "src/services/user_service.ts",
                "export function getUser() { return 1; }\n",
            ),
            (
                "src/store/repo.ts",
                "export function load() { return 2; }\n",
            ),
        ],
        None,
    );
    let p3 = cache
        .get_or_load(&store, None, &cancel)
        .expect("generation invalidated load")
        .expect("generation exists");
    assert_eq!(cache.misses(), 2);
    assert_eq!(cache.hits(), 1);
    assert_eq!(p3.generation_id, 2);
    assert!(p3.subsystems.iter().any(|s| s.subsystem_id == "src/store"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn architecture_cache_invalidates_when_stacked_delta_changes() {
    let root = scratch_dir("stacked-delta");
    let anchor = root.join("anchor");
    fs::create_dir_all(anchor.join("src/api")).expect("create src/api");
    let routes_src = "export function handle() { return 1; }\n";
    fs::write(anchor.join("src/api/routes.ts"), routes_src).expect("write routes.ts");

    run_git(&anchor, &["init", "-q"]);
    run_git(&anchor, &["add", "."]);
    run_git(
        &anchor,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"],
    );
    let head = run_git(&anchor, &["rev-parse", "HEAD"]);

    let db_path = anchor.join(".devcouncil/codeintel/devmap.sqlite");
    fs::create_dir_all(db_path.parent().unwrap()).expect("create store dir");
    let store = Store::open(&db_path).expect("open anchor store");
    store
        .bind_repo_root(&anchor.canonicalize().expect("canonical anchor"))
        .expect("bind root");
    commit_files(&store, &[("src/api/routes.ts", routes_src)], Some(&head));
    let _ = store.write_latest_csr_sidecar().expect("write csr");

    let lane = root.join("lane-1");
    run_git(
        &anchor,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "lane-1",
            lane.to_str().unwrap(),
        ],
    );
    provision_stacked_worktree(&anchor, &lane).expect("provision stacked worktree");

    let mut stacked = StackedStore::open(&lane).expect("open stacked");
    let cache = ArchitectureCache::new();
    let cancel = Cancel::new();

    let p1 = cache
        .get_or_load(&store, Some(&stacked), &cancel)
        .expect("initial stacked load")
        .expect("generation exists");
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), 0);
    assert!(!p1
        .subsystems
        .iter()
        .any(|s| s.subsystem_id == "src/billing"));

    // Repeat hits cache.
    let p2 = cache
        .get_or_load(&store, Some(&stacked), &cancel)
        .expect("cached stacked load")
        .expect("generation exists");
    assert_eq!(cache.misses(), 1);
    assert_eq!(cache.hits(), 1);
    assert!(std::sync::Arc::ptr_eq(&p1, &p2));

    // Edit worktree and sync into delta.sqlite -> cache must invalidate.
    fs::create_dir_all(lane.join("src/billing")).expect("create billing dir");
    fs::write(
        lane.join("src/billing/invoice.ts"),
        "export function charge() { return 42; }\n",
    )
    .expect("write invoice.ts");
    stacked.sync_worktree().expect("sync worktree");
    assert!(stacked.has_delta_changes());

    let p3 = cache
        .get_or_load(&store, Some(&stacked), &cancel)
        .expect("post-delta load")
        .expect("generation exists");
    assert_eq!(
        cache.misses(),
        2,
        "delta.sqlite change must invalidate cache"
    );
    assert_eq!(cache.hits(), 1);
    assert!(p3
        .subsystems
        .iter()
        .any(|s| s.subsystem_id == "src/billing"));

    // Subsequent query with same delta hits cache again.
    let p4 = cache
        .get_or_load(&store, Some(&stacked), &cancel)
        .expect("post-delta cached load")
        .expect("generation exists");
    assert_eq!(cache.misses(), 2);
    assert_eq!(cache.hits(), 2);
    assert!(std::sync::Arc::ptr_eq(&p3, &p4));

    let _ = fs::remove_dir_all(&root);
}
