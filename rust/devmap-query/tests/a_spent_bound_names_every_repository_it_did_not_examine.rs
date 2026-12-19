//! A workspace answer under a [`WorkspaceBound`] that runs out names every
//! repository it did not examine, with the reason.
//!
//! A long-lived server cannot let a 21-repository workspace answer run past its
//! own call timeout: the timeout cancels the call and the caller gets nothing.
//! So the server stops starting work at a deadline under that timeout and
//! returns what it reached. That is only honest if the repositories it never
//! reached are reported — an answer over the ones that fitted reads exactly
//! like the whole otherwise.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use devmap_extract::extract_file;
use devmap_query::workspace::{Workspace, WorkspaceRepo};
use devmap_query::{
    federate_impact_in, link_candidates, workspace_search, Cancel, Freshness, OpenedWorkspace,
    WorkspaceBound,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

/// A counter as well as pid and time: tests run on parallel threads of one
/// process, and macOS's clock is coarse enough for two to read the same time.
static SEQUENCE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

fn scratch(tag: &str) -> PathBuf {
    let seq = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "devmap-ws-bound-{tag}-{seq}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// A repository whose store holds one exported function, `shared_name`.
fn repo(dir: &Path, name: &str) -> WorkspaceRepo {
    let root = dir.join(name);
    std::fs::create_dir_all(&root).unwrap();
    let source = "def shared_name():\n    return 1\n";
    std::fs::write(root.join("lib.py"), source).unwrap();
    let extractions = vec![extract_file("lib.py", source)];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let repo = WorkspaceRepo {
        name: name.to_string(),
        root: root.clone(),
        db: ".devcouncil/codeintel/devmap.sqlite".to_string(),
    };
    let db = repo.db_path();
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
    repo
}

fn workspace(dir: &Path) -> Workspace {
    Workspace {
        version: 1,
        repos: vec![repo(dir, "alpha"), repo(dir, "beta")],
    }
}

fn opened(registry: &Workspace, bound: WorkspaceBound) -> OpenedWorkspace {
    OpenedWorkspace::from_registry(registry, Freshness::GenerationOnly).with_bound(bound)
}

fn expired() -> WorkspaceBound {
    WorkspaceBound {
        deadline: Some(Instant::now() - Duration::from_secs(1)),
        cancel: None,
    }
}

#[test]
fn an_expired_deadline_reports_every_repository_as_not_examined() {
    let dir = scratch("deadline");
    let registry = workspace(&dir);
    let why = "not examined: the call's time budget ran out";

    let found =
        workspace_search(&opened(&registry, expired()), "shared_name", 2000, false).unwrap();
    assert_eq!(found.repos_queried, 0);
    assert_eq!(found.items.len(), 0);
    let names: Vec<&str> = found
        .unavailable
        .iter()
        .map(|row| row.repo.as_str())
        .collect();
    assert_eq!(names, ["alpha", "beta"], "{:?}", found.unavailable);
    assert!(
        found
            .unavailable
            .iter()
            .all(|row| row.reason.starts_with(why)),
        "{:?}",
        found.unavailable
    );

    let links = link_candidates(&opened(&registry, expired())).unwrap();
    let gaps: Vec<&str> = links
        .coverage_gaps
        .iter()
        .map(|row| row.repo.as_str())
        .collect();
    assert_eq!(gaps, ["alpha", "beta"], "{:?}", links.coverage_gaps);
    assert!(
        links
            .coverage_gaps
            .iter()
            .all(|row| row.reason.starts_with(why)),
        "{:?}",
        links.coverage_gaps
    );

    let impact =
        federate_impact_in(&opened(&registry, expired()), "shared_name", None, 200).unwrap();
    assert_eq!(impact.repos_queried, 0);
    assert_eq!(impact.repos_unexamined, ["alpha", "beta"]);
    assert!(impact.walk_incomplete.is_some());
    assert!(
        impact.repos_degraded.len() == 2
            && impact
                .repos_degraded
                .iter()
                .all(|row| row.degraded_reason.starts_with(why)),
        "{:?}",
        impact.repos_degraded
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_cancelled_call_says_it_was_cancelled() {
    let dir = scratch("cancel");
    let registry = workspace(&dir);
    let cancel = Cancel::new();
    cancel.cancel();
    let found = workspace_search(
        &opened(
            &registry,
            WorkspaceBound {
                deadline: None,
                cancel: Some(cancel),
            },
        ),
        "shared_name",
        2000,
        false,
    )
    .unwrap();
    assert_eq!(found.repos_queried, 0);
    assert!(
        found.unavailable.len() == 2
            && found.unavailable.iter().all(|row| row
                .reason
                .starts_with("not examined: the call was cancelled")),
        "{:?}",
        found.unavailable
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The control: the same registry with no bound is read in full, so what
/// stopped the two answers above was the bound and nothing else.
#[test]
fn an_unbounded_answer_reads_every_repository() {
    let dir = scratch("unbounded");
    let registry = workspace(&dir);
    let found = workspace_search(
        &opened(&registry, WorkspaceBound::default()),
        "shared_name",
        2000,
        false,
    )
    .unwrap();
    assert_eq!(found.repos_queried, 2, "{:?}", found.unavailable);
    assert!(found.unavailable.is_empty());
    let impact = federate_impact_in(
        &opened(&registry, WorkspaceBound::default()),
        "shared_name",
        None,
        200,
    )
    .unwrap();
    assert_eq!(impact.repos_queried, 2, "{:?}", impact.repos_degraded);
    let _ = std::fs::remove_dir_all(&dir);
}
