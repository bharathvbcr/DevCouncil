//! Worktree index seeding:
//! - `devmap build --seed-from <main>`: stages a linked worktree's store from its
//!   main checkout's into `<db>.seed-<pid>`, runs the incremental build on the
//!   staged store, and atomically publishes `devmap.sqlite` only once the
//!   worktree's own generation is committed.
//! - `devmap seed [--from <checkout>] [--stacked [--no-gc-bases]] [--sync-delta] [--gc-bases] [path]`:
//!   sub-15ms CoW/WAL-healing standalone seeding from any registered checkout of
//!   the same repository, or zero-copy stacked delta provisioning (`stack_lease.json`
//!   and `delta.sqlite` over the lane's own clone of a base published to
//!   `.git/devmap/bases/<gen>-<head12>-<src8>/`).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context};
use devmap_extract::paths::{
    code_graph_path, compact_code_graph_path, csr_path_for_store, main_checkout_of,
    registered_common_git_dir, repo_map_path, same_registered_repo, state_dir, store_path,
};
use devmap_query::{
    gc_bases_with_policy, provision_stacked_worktree_with_gc,
    seed_derived_artifacts_and_reuse_caches, GcBasesPolicy, GcBasesReport, StackedStore,
    SyncTarget, DEFAULT_BASES_MAX_BYTES,
};
use devmap_store::index_origin::OriginKind;
use devmap_store::seed::{self, CopiedFrom, SeedMethod};
use devmap_store::{PendingWatermark, Store};

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::output::emit_json;
use crate::reporter::ProgressReporter;

#[derive(clap::Args)]
#[group(id = "Seed")]
pub(crate) struct Args {
    /// Registered checkout of the same repository to seed from (defaults to main checkout).
    #[arg(long, value_parser = root_parser())]
    pub(crate) from: Option<PathBuf>,

    /// Provision a zero-copy stacked worktree (`stack_lease.json` + `delta.sqlite`)
    /// over the lane's own immutable clone of a shared base snapshot instead of
    /// a writable `devmap.sqlite`.
    #[arg(long)]
    pub(crate) stacked: bool,

    /// Synchronize uncommitted/diverged git paths into an existing stacked `delta.sqlite`.
    #[arg(long)]
    pub(crate) sync_delta: bool,

    /// Garbage-collect base snapshots under `<common_git_dir>/devmap/bases/`:
    /// expires dead worktree leases, removes unreferenced superseded generations
    /// and orphaned donors, enforces `--bases-max-bytes` (default 4 GiB) while
    /// exempting actively leased blobs and live donors' newest generations, and
    /// cleans abandoned staging directories.
    #[arg(long)]
    pub(crate) gc_bases: bool,

    /// Maximum total byte budget for `<common_git_dir>/devmap/bases/` during
    /// `--gc-bases` or automatic `--stacked` GC (default: 4 GiB). Blobs pinned
    /// by live worktree leases or a live donor's newest generation are exempt
    /// from over-budget eviction.
    #[arg(long, value_name = "BYTES")]
    pub(crate) bases_max_bytes: Option<u64>,

    /// With `--stacked`: skip the bounded base-snapshot collection that runs
    /// after the lane is provisioned.
    #[arg(long, requires = "stacked")]
    pub(crate) no_gc_bases: bool,

    /// Target worktree root.
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let root = cli
        .root_hint()
        .canonicalize()
        .with_context(|| format!("cannot resolve worktree root {}", cli.root_hint().display()))?;

    if args.gc_bases {
        let common = registered_common_git_dir(&root).ok_or_else(|| {
            anyhow!(
                "{} is not a registered git checkout; cannot locate common git dir",
                root.display()
            )
        })?;
        let policy = GcBasesPolicy {
            max_bytes: Some(args.bases_max_bytes.unwrap_or(DEFAULT_BASES_MAX_BYTES)),
            ..GcBasesPolicy::default()
        };
        let report = gc_bases_with_policy(&common, &policy)?;
        if cli.json {
            emit_json(cli, &serde_json::to_value(&report)?)?;
        } else {
            outln!(
                "removed={} retained={} orphaned_donors={} expired_leases={} stale_stages={} deferred={} reclaimed_bytes={}",
                report.removed_generations.len(),
                report.retained_generations.len(),
                report.removed_orphaned_donors,
                report.removed_expired_leases,
                report.removed_stale_stages,
                report.deferred,
                report.reclaimed_bytes,
            );
        }
        return Ok(());
    }

    if args.sync_delta {
        let mut stacked = match StackedStore::open_if_leased_for_sync(&root)? {
            SyncTarget::Lane(lane) => lane,
            SyncTarget::RetiredStaleLease => {
                if cli.json {
                    emit_json(cli, &serde_json::json!({ "retired_stale_lease": true }))?;
                } else {
                    outln!(
                        "retired the stale stack lease of {} (it has its own store); nothing to sync",
                        root.display()
                    );
                }
                return Ok(());
            }
            SyncTarget::NoLease => {
                bail!("{} has no stack lease; nothing to sync", root.display())
            }
        };
        let report = stacked.sync_worktree()?;
        if cli.json {
            emit_json(cli, &serde_json::to_value(&report)?)?;
        } else {
            outln!(
                "synced={} deleted={} cleaned={} rebased={} refused={}",
                report.synced_files,
                report.deleted_files,
                report.cleaned_files,
                report.rebased_to_standalone.is_some(),
                report.refused_files,
            );
        }
        return Ok(());
    }

    let source = match &args.from {
        Some(explicit) => {
            let resolved = explicit
                .canonicalize()
                .with_context(|| format!("cannot resolve --from {}", explicit.display()))?;
            if resolved == root {
                bail!(
                    "devmap seed: source checkout {} is the target checkout itself",
                    resolved.display()
                );
            }
            if !same_registered_repo(&resolved, &root) {
                bail!(
                    "devmap seed: {} and {} are not registered checkouts of the same repository",
                    resolved.display(),
                    root.display()
                );
            }
            resolved
        }
        None => main_checkout_of(&root).ok_or_else(|| {
            anyhow!(
                "devmap seed: {} is not a registered linked worktree (or pass --from <checkout>)",
                root.display()
            )
        })?,
    };

    let started = std::time::Instant::now();
    if args.stacked {
        let mut gc_policy = GcBasesPolicy::automatic();
        if let Some(max_bytes) = args.bases_max_bytes {
            gc_policy.max_bytes = Some(max_bytes);
        }
        let (lease, bases_gc) = provision_stacked_worktree_with_gc(
            &source,
            &root,
            (!args.no_gc_bases).then_some(&gc_policy),
        )?;
        let bases_gc = bases_gc.map(|outcome| report_automatic_bases_gc(&root, outcome));
        let mut stacked = StackedStore::open(&root)?;
        let sync = stacked.sync_worktree()?;
        let elapsed_ms = started.elapsed().as_millis();
        let payload = serde_json::json!({
            "mode": "stacked",
            "root": root,
            "source": source,
            "generation_id": lease.generation_id,
            "base_dir": lease.base_dir(),
            "base_sqlite_path": lease.base_sqlite_path(),
            "synced_files": sync.synced_files,
            "deleted_files": sync.deleted_files,
            "refused_files": sync.refused_files,
            "rebased_to_standalone": sync.rebased_to_standalone,
            "bases_gc": bases_gc,
            "elapsed_ms": elapsed_ms,
        });
        if cli.json {
            emit_json(cli, &payload)?;
        } else {
            outln!(
                "stacked {} from {} (gen #{}, {} ms)",
                root.display(),
                source.display(),
                lease.generation_id,
                elapsed_ms
            );
        }
        return Ok(());
    }

    let source_store = store_path(&source);
    let target_db = cli.db();
    if source_store == target_db {
        bail!(
            "devmap seed: source and target resolve to the same store ({})",
            source_store.display()
        );
    }
    ensure_target_absent(&target_db)?;
    if let Some(parent) = target_db.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let own_store = seed::is_own_store(&target_db, &root);

    let _writer = Store::lock_writer_at(&target_db, Store::WRITER_LOCK_WAIT)?;
    // Another seed may have placed the store while this one waited.
    ensure_target_absent(&target_db)?;
    let staged = seed::sidecar(&target_db, &format!(".seed-{}", std::process::id()));
    seed::discard_staged(&staged);
    sweep_dead_staging(&target_db);
    let staged_outcome = (|| -> anyhow::Result<(SeedMethod, bool)> {
        // A seed stamps the lane's HEAD on what it places, whether it keeps the
        // donor's graph or builds the lane's own, so a HEAD that cannot be read
        // is a refusal on both paths: a store placed under the donor's stamp
        // would read as another commit's, and one stamped "unavailable" as no
        // commit's. Only `devmap seed` refuses. `build --seed-from` and a plain
        // `devmap build` keep the "unavailable" fallback (build.rs), because a
        // build must still index a tree whose HEAD cannot be read.
        // Ruling (2026-11-10): `build --seed-from` and a plain build keep the
        // "unavailable" stamp rather than refuse, because the SessionStart hook
        // runs `--seed-from` automatically (hook.rs:2153-2170), often where `git`
        // does not resolve, and a refusal would leave no store; the graph is
        // correct and only the head is unknown. `devmap status` does not report
        // it: on a fixture (a lane with a corrupt HEAD, seeded by
        // `build --seed-from`) the generations row holds head "unavailable" while
        // `status --json` has no head field and reports `is_fresh: true` and
        // `degraded_reason: null`, so the unknown head is invisible there.
        let lane_head = devmap_store::current_git_head(&root).with_context(|| {
            format!(
                "cannot read the HEAD of {} to stamp the seeded store",
                root.display()
            )
        })?;
        let m = seed::stage_seed_healing_wal(&source_store, &staged)
            .with_context(|| format!("cannot seed from {}", source_store.display()))?;
        seed_resolver_snapshot(&source_store, &staged);
        let from = if main_checkout_of(&root).as_ref() == Some(&source) {
            CopiedFrom::MainCheckout {
                root: &source,
                store: &source_store,
            }
        } else {
            CopiedFrom::Elsewhere
        };
        seed::rebind_staged(&staged, &root, from)?;
        let staged_store = Store::open(&staged)
            .with_context(|| "the seeded store cannot be opened by this devmap".to_string())?;
        if let Some(damage) = staged_store.search_index_unreadable()? {
            bail!(
                "the donor devmap store {} has a damaged search index ({damage}); run `devmap build --full` on {} before seeding",
                source_store.display(),
                source.display(),
            );
        }
        let tree_matches_donor = staged_store.latest_generation_matches_working_tree()?
            && staged_store
                .latest_budget_refusals()?
                .is_none_or(|refused| refused.total == 0);
        if tree_matches_donor {
            // The lane's tree is the donor's, so its graph is the donor's; only
            // the HEAD it is stamped with can differ.
            if staged_store.latest_generation_head_sha()?.as_deref() != Some(lane_head.as_str()) {
                staged_store.restamp_latest_head_keeping_seed_rebind(&lane_head)?;
            }
            stage_donor_csr(&staged_store, &csr_path_for_store(&source_store), &staged)?;
            drop(staged_store);
        } else {
            drop(staged_store);
            if own_store {
                seed_resolution_reuse_dirs(&source, &root);
            }
            crate::commands::build::build_staged_seed_store(&staged, &root)?;
            // The staged build took its own writer lock; it is private to this
            // pid and released, so it is removed rather than left beside the store.
            seed::remove_staged_writer_lock(&staged)?;
        }
        seed::settle_staged(&staged)?;
        place_staged(&staged, &target_db, Over::Nothing)?;
        Ok((m, tree_matches_donor))
    })();
    let (method, tree_matches_donor) = match staged_outcome {
        Ok(pair) => pair,
        Err(err) => {
            seed::discard_staged(&staged);
            // The staged build may have taken its writer lock before it failed.
            return Err(match seed::remove_staged_writer_lock(&staged) {
                Ok(()) => err,
                Err(lock) => err.context(format!(
                    "and the staged writer lock could not be removed: {lock:#}"
                )),
            });
        }
    };

    // The store is placed: nothing after this point may fail the command. When
    // the lane's tree matched the donor's, seed consumer artifacts and reuse
    // caches as a best-effort note; when the lane diverged, `resolution-reuse-*`
    // was already seeded and, by the staged incremental build, rebound to that
    // build's generation (the binding names a generation row, which the placed
    // store keeps, not the staged path), and donor artifacts would describe the
    // wrong tree.
    if tree_matches_donor && own_store {
        if let Err(error) = seed_derived_artifacts_and_reuse_caches(&source, &root) {
            eprintln!(
                "devmap seed: store placed at {}, but derived artifacts were not seeded (the next manifest is written in full): {error:#}",
                target_db.display()
            );
        }
    }

    let elapsed_ms = started.elapsed().as_millis();
    let payload = serde_json::json!({
        "mode": "cow",
        "method": method.label(),
        "root": root,
        "source": source,
        "db_path": target_db,
        "elapsed_ms": elapsed_ms,
    });
    if cli.json {
        emit_json(cli, &payload)?;
    } else {
        outln!(
            "seeded {} from {} by {} in {} ms",
            target_db.display(),
            source_store.display(),
            method.label(),
            elapsed_ms
        );
    }
    Ok(())
}

/// `seed::stage_donor_csr` for a staged store, saying so on stderr when the
/// donor's sidecar was not the staged store's and a fresh one replaced it.
fn stage_donor_csr(staged_store: &Store, donor_csr: &Path, staged_db: &Path) -> anyhow::Result<()> {
    if let seed::DonorCsr::Rejected { reason } =
        seed::stage_donor_csr(staged_store, donor_csr, staged_db)?
    {
        eprintln!(
            "devmap seed: the donor CSR {} was not kept ({reason}); wrote a fresh one",
            donor_csr.display()
        );
    }
    Ok(())
}

pub(crate) struct Plan {
    root: PathBuf,
    main: PathBuf,
    source_store: PathBuf,
}

/// Clear what killed seeds left beside `target`, with its writer lock held.
/// Hygiene only: a failure is reported and the seed goes on.
/// The automatic collection's outcome as the `bases_gc` field of the stacked
/// seed's JSON. It never fails the seed; what it could not do goes to stderr.
fn report_automatic_bases_gc(
    root: &Path,
    outcome: anyhow::Result<GcBasesReport>,
) -> serde_json::Value {
    match outcome {
        Ok(report) => {
            if !report.failures.is_empty() {
                eprintln!(
                    "devmap: the base snapshot collection after stacking {} could not remove {} entr{}: {}",
                    root.display(),
                    report.failures.len(),
                    if report.failures.len() == 1 { "y" } else { "ies" },
                    report.failures.join("; ")
                );
            }
            serde_json::to_value(&report).unwrap_or_else(|err| {
                serde_json::json!({ "error": format!("cannot encode the collection report: {err}") })
            })
        }
        Err(err) => {
            eprintln!(
                "devmap: the base snapshot collection after stacking {} failed: {err:#}",
                root.display()
            );
            serde_json::json!({ "error": format!("{err:#}") })
        }
    }
}

fn sweep_dead_staging(target: &Path) {
    let swept = seed::sweep_dead_staging(target);
    if swept.removed > 0 {
        eprintln!(
            "devmap: removed {} staging file(s) left beside {} by a seed that did not finish",
            swept.removed,
            target.display()
        );
    }
    if !swept.failures.is_empty() {
        eprintln!(
            "devmap: could not clear {} old seed staging file(s) ({} removed): {}",
            swept.failures.len(),
            swept.removed,
            swept.failures.join("; ")
        );
    }
}

/// RAII guard for a staged `--seed-from` database (`<db>.seed-<pid>`).
///
/// Keeping the seeded store off `cli.db()` until the worktree's own generation
/// is committed prevents concurrent `SessionStart` hooks and `status` readers
/// from seeing the main checkout's symbol counts as this worktree's.
pub(crate) struct StagedSeed<'a> {
    plan: &'a Plan,
    final_db: PathBuf,
    staged_db: PathBuf,
    committed: bool,
}

impl<'a> StagedSeed<'a> {
    pub(crate) fn staged_path(&self) -> &Path {
        &self.staged_db
    }

    /// Place the staged store (and its CSR sidecar) at the final path.
    ///
    /// `tree_matches_donor` says the staged store still describes the donor's
    /// tree, so the donor's CSR sidecar is its CSR too. A store that was built
    /// further carries its own sidecar, written before this call.
    pub(crate) fn commit(
        mut self,
        progress: &ProgressReporter,
        tree_matches_donor: bool,
    ) -> anyhow::Result<Store> {
        if tree_matches_donor {
            let staged_store = Store::open(&self.staged_db).with_context(|| {
                format!("cannot reopen staged store {}", self.staged_db.display())
            })?;
            stage_donor_csr(
                &staged_store,
                &csr_path_for_store(&self.plan.source_store),
                &self.staged_db,
            )?;
            drop(staged_store);
        }
        seed::settle_staged(&self.staged_db)?;
        place_staged(&self.staged_db, &self.final_db, Over::Nothing)?;
        self.committed = true;
        self.plan.seed_artifacts(progress);
        Store::open(&self.final_db)
            .with_context(|| format!("cannot reopen placed store {}", self.final_db.display()))
    }
}

impl Drop for StagedSeed<'_> {
    fn drop(&mut self) {
        if !self.committed {
            seed::discard_staged(&self.staged_db);
        }
    }
}

/// Whether the index at `db` was made from the files of the checkout it is in. A
/// store that cannot be read does not say so; one that is not there has no other.
pub(crate) fn is_built_here(db: &Path) -> bool {
    std::fs::symlink_metadata(db).is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        || Store::open_read_only(db)
            .and_then(|store| store.index_origin())
            .is_ok_and(|origin| origin.kind == OriginKind::Built)
}

/// A full build of a checkout whose index was not made there.
///
/// It is written to a new file, which then takes the old one's place. Built into
/// the old one, it would keep rows it did not make: a write reuses a stored row
/// when the digest beside it is the one it was going to store, and whoever made the
/// old file chose the digest and the row.
pub(crate) struct FreshStore {
    staged_db: PathBuf,
    final_db: PathBuf,
    /// Where the old store's queue stood when this build began to read the tree.
    asked_before: PendingWatermark,
    committed: bool,
}

impl FreshStore {
    /// Call with the writer lock of `db`, which `old` was opened from.
    pub(crate) fn beside(db: PathBuf, old: Store) -> anyhow::Result<Self> {
        let asked_before = old.pending_watermark()?;
        drop(old);
        ensure_replaceable(&db)?;
        let staged_db = seed::sidecar(&db, &format!(".seed-{}", std::process::id()));
        seed::discard_staged(&staged_db);
        sweep_dead_staging(&db);
        // An import brings resolved edges in these too, and a later build carries
        // forward the digest of each blob it did not write itself.
        Store::remove_resolver_caches(&db)
            .with_context(|| format!("cannot remove the resolver caches of {}", db.display()))?;
        Ok(Self {
            staged_db,
            final_db: db,
            asked_before,
            committed: false,
        })
    }

    pub(crate) fn staged_path(&self) -> &Path {
        &self.staged_db
    }

    /// Put the new store in the old one's place. A path queued since the build
    /// began may be an edit it did not see, so it goes along.
    pub(crate) fn commit(mut self) -> anyhow::Result<Store> {
        let asked_since = Store::open_read_only(&self.final_db)
            .and_then(|old| old.pending_paths_after(&self.asked_before))
            .with_context(|| format!("cannot read the queue of {}", self.final_db.display()))?;
        if !asked_since.is_empty() {
            Store::open(&self.staged_db)?.enqueue_pending_paths(&asked_since)?;
        }
        seed::settle_staged(&self.staged_db)?;
        seed::remove_staged_writer_lock(&self.staged_db)?;
        place_staged(&self.staged_db, &self.final_db, Over::TheOldStore)?;
        self.committed = true;
        Store::open(&self.final_db)
            .with_context(|| format!("cannot reopen placed store {}", self.final_db.display()))
    }
}

impl Drop for FreshStore {
    fn drop(&mut self) {
        if !self.committed {
            seed::discard_staged(&self.staged_db);
            if let Err(error) = seed::remove_staged_writer_lock(&self.staged_db) {
                eprintln!("devmap: {error:#}");
            }
        }
    }
}

/// Windows renames nothing over a file that another process has open. That is
/// found out here, before the build, and not after it. A virus scanner holds a
/// file for a moment only, so a held one is asked about again for a while.
#[cfg(windows)]
fn ensure_replaceable(db: &Path) -> anyhow::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let mut tries = 0;
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(db)
        {
            Ok(_) => return Ok(()),
            Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                if tries == 20 {
                    bail!(
                        "{} cannot be replaced while another process has it open. Stop the \
                         devmap daemon and every program that runs a devmap MCP server for \
                         this checkout, then run the same command again",
                        db.display()
                    );
                }
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot open {}", db.display()))
            }
        }
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

#[cfg(not(windows))]
fn ensure_replaceable(_db: &Path) -> anyhow::Result<()> {
    Ok(())
}

/// Validate `seed_from` against the worktree this build is for. Nothing is
/// created or written.
///
/// The one accepted source for `build --seed-from` is what [`crate::hook::main_checkout_of`]
/// resolves for `root`: the worktree's registered main checkout.
pub(crate) fn plan(cli: &Cli, seed_from: &Path) -> anyhow::Result<Plan> {
    let root = cli
        .root_hint()
        .canonicalize()
        .context("--seed-from: cannot resolve the worktree being built")?;
    let Some(main) = crate::hook::main_checkout_of(&root) else {
        bail!(
            "--seed-from: {} is not a registered linked worktree, so it has no main checkout \
             to seed from",
            root.display()
        );
    };
    let named = seed_from
        .canonicalize()
        .with_context(|| format!("--seed-from: cannot resolve {}", seed_from.display()))?;
    if named != main {
        bail!(
            "--seed-from: {} is not the main checkout of {} (that is {}); a store is only \
             seeded from the checkout its worktree was created from",
            named.display(),
            root.display(),
            main.display()
        );
    }
    let source_store = store_path(&main);
    if source_store == cli.db() {
        bail!(
            "--seed-from: the main checkout and this worktree resolve to the same store ({}); \
             a store shared through DEVMAP_HOME cannot be seeded",
            source_store.display()
        );
    }
    Ok(Plan {
        root,
        main,
        source_store,
    })
}

/// The error to stop on when a seed from `source` failed with `error` because
/// the disk had no room to upgrade the copy: a cold build writes a whole store
/// to that same disk. `None` for every other failure, which a cold build may
/// answer.
fn no_room_for_a_seed(source: &Path, error: &anyhow::Error) -> Option<anyhow::Error> {
    let full = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<devmap_store::NoRoomForUpgrade>())?;
    Some(anyhow::anyhow!(
        "no index was made: upgrading a copy of {} asks for {} MiB of free space on this \
         worktree's disk; {} MiB are free, and a build without the copy needs room as well. \
         Make room and run the same command again",
        source.display(),
        full.needed.div_ceil(1 << 20),
        full.free >> 20
    ))
}

impl Plan {
    /// Stage a seeded store at `<cli.db()>.seed-<pid>` and clone `resolution-reuse-*`
    /// directories (each with its generation binding, kept only if the donor did
    /// not write during the copy), or say why not and leave the build to start
    /// cold. An error is a disk too full for the seed, which is too full for a
    /// cold build as well. Call with the writer lock held.
    pub(crate) fn stage<'a>(
        &'a self,
        cli: &Cli,
        progress: &ProgressReporter,
    ) -> anyhow::Result<Option<StagedSeed<'a>>> {
        let db = cli.db();
        match std::fs::symlink_metadata(&db) {
            Ok(_) => {
                eprintln!(
                    "devmap: --seed-from ignored, {} already exists",
                    db.display()
                );
                return Ok(None);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                eprintln!(
                    "devmap: --seed-from not used, cold build instead: cannot inspect {}: {error}",
                    db.display()
                );
                return Ok(None);
            }
        }
        let started = std::time::Instant::now();
        let staged = seed::sidecar(&db, &format!(".seed-{}", std::process::id()));
        seed::discard_staged(&staged);
        sweep_dead_staging(&db);
        match self.stage_into(&staged) {
            Ok(method) => {
                if seed::is_own_store(&db, &self.root) {
                    self.seed_resolution_reuse();
                }
                progress.note(format_args!(
                    "seeded {} from {} by {} in {} ms",
                    db.display(),
                    self.source_store.display(),
                    method.label(),
                    started.elapsed().as_millis()
                ));
                Ok(Some(StagedSeed {
                    plan: self,
                    final_db: db,
                    staged_db: staged,
                    committed: false,
                }))
            }
            Err(error) => {
                seed::discard_staged(&staged);
                if let Some(stop) = no_room_for_a_seed(&self.source_store, &error) {
                    return Err(stop);
                }
                eprintln!("devmap: --seed-from not used, cold build instead: {error:#}");
                Ok(None)
            }
        }
    }

    fn seed_resolution_reuse(&self) {
        seed_resolution_reuse_dirs(&self.main, &self.root);
    }

    /// Clone the main checkout's manifest artifacts beside the placed store so
    /// this worktree's manifest writer patches them block by block instead of
    /// writing them afresh.
    fn seed_artifacts(&self, progress: &ProgressReporter) -> bool {
        // What is there came from an index that is gone, and would stay in the
        // way of the donor's.
        if let Err(error) = devmap_query::remove_own_exports(&self.root) {
            eprintln!("devmap: --seed-from could not delete an earlier exported file: {error:#}");
        }
        // Files exported from an index that was not cleaned are as old as it is.
        // The build writes them in full.
        if !Store::open_read_only(&self.source_store)
            .and_then(|donor| donor.may_hold_older_text())
            .is_ok_and(|may_hold| !may_hold)
        {
            return false;
        }
        let mut placed = false;
        let pairs = [
            (repo_map_path(&self.main), repo_map_path(&self.root)),
            (code_graph_path(&self.main), code_graph_path(&self.root)),
            (
                compact_code_graph_path(&self.main),
                compact_code_graph_path(&self.root),
            ),
        ];
        for (source, target) in pairs {
            match seed::seed_artifact(&source, &target) {
                Ok(Some(method)) => {
                    placed = true;
                    progress.note(format_args!(
                        "seeded {} by {}",
                        target.display(),
                        method.label()
                    ));
                }
                Ok(None) => {}
                Err(error) => eprintln!(
                    "devmap: --seed-from did not seed {} (its next manifest is written in full): {error:#}",
                    target.display()
                ),
            }
        }
        placed
    }

    fn stage_into(&self, staged: &Path) -> anyhow::Result<SeedMethod> {
        let method = seed::stage_seed(&self.source_store, staged)
            .with_context(|| format!("cannot copy {}", self.source_store.display()))?;
        seed_resolver_snapshot(&self.source_store, staged);
        seed::rebind_staged(
            staged,
            &self.root,
            CopiedFrom::MainCheckout {
                root: &self.main,
                store: &self.source_store,
            },
        )?;
        Store::open(staged)
            .with_context(|| "the seed store cannot be opened by this devmap".to_string())?;
        seed::settle_staged(staged)?;
        Ok(method)
    }
}

/// Clone `source_root`'s `resolution-reuse-*` directories into `target_root`'s
/// state directory. The donor's `generation.json` binding names the generation
/// row the seeded store carries, so it stays valid in the copy; the donor's
/// writer lock is not held here, so [`seed::seed_reuse_directory`] drops the
/// copied binding unless the donor's was unchanged across the copy.
/// Best-effort: a cache that did not seed costs a cold resolve.
fn seed_resolution_reuse_dirs(source_root: &Path, target_root: &Path) {
    let src_state = state_dir(source_root);
    let dst_state = state_dir(target_root);
    if let Ok(entries) = std::fs::read_dir(&src_state) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if let Some(name_str) = name.to_str() {
                if name_str.starts_with("resolution-reuse-") && entry.path().is_dir() {
                    let _ = seed::seed_reuse_directory(&entry.path(), &dst_state.join(name_str));
                }
            }
        }
    }
}

/// Clone the donor's resolver snapshot beside the staged store, so the first
/// edit after a seed resolves only what it affects. Best-effort: the store
/// names the snapshot by digest, so one the donor replaced during the copy is
/// ignored, and that build resolves every file.
fn seed_resolver_snapshot(source_store: &Path, staged_db: &Path) {
    let (Some(source), Some(target)) = (
        devmap_store::resolver_snapshot_sidecar_path(source_store),
        devmap_store::resolver_snapshot_sidecar_path(staged_db),
    ) else {
        return;
    };
    if seed::remove_file_if_present(&target).is_ok() && source.is_file() {
        let _ = seed::clone_or_copy(&source, &target);
    }
}

/// Refuse a target that is present in any form, a dangling symlink included
/// (`exists()` follows it and calls it absent). A target that cannot be
/// inspected is a refusal, not an absence.
fn ensure_target_absent(target_db: &Path) -> anyhow::Result<()> {
    match std::fs::symlink_metadata(target_db) {
        Ok(_) => bail!(
            "devmap seed: target store {} already exists",
            target_db.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", target_db.display())),
    }
}

/// What may be at the path a staged store is placed at.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Over {
    Nothing,
    /// The store whose writer lock the caller holds.
    TheOldStore,
}

/// Place a settled staged store, and its sidecars when it has them, at
/// `final_db`, where only what `over` names may be and whose writer lock the
/// caller holds.
///
/// Any `-wal` / `-shm` / `-journal` beside `final_db` are swept
/// first so SQLite cannot replay stale frames onto the placed store. The
/// sidecars go first and are withdrawn if the store then fails to place, so a
/// store is never paired with a sidecar of another generation, and no step's
/// failure is dropped. A sidecar the staged store does not bring is swept from
/// the final path: one left there by an earlier store describes another
/// generation, and readers check only a generation number or the artifacts'
/// stat.
///
/// The artifact stamp is renamed, not rewritten at the final path: the build
/// that wrote it ran against the staged path, nothing may exist at the final
/// path before the whole set is placed, and nothing may remain at the staged
/// path after.
fn place_staged(staged_db: &Path, final_db: &Path, over: Over) -> anyhow::Result<()> {
    if over == Over::Nothing {
        ensure_target_absent(final_db)?;
    }
    for suffix in seed::SQLITE_SIDECARS {
        seed::remove_file_if_present(&seed::sidecar(final_db, suffix))?;
    }
    // The staged store shares its directory, so its resolver snapshot is
    // already at the final path. One the store does not name by digest was left
    // by another store.
    if !devmap_store::store_names_its_resolver_snapshot(staged_db) {
        if let Some(resolver_sidecar) = devmap_store::resolver_snapshot_sidecar_path(final_db) {
            seed::remove_file_if_present(&resolver_sidecar)?;
        }
    }
    let mut placed: Vec<PathBuf> = Vec::new();
    for suffix in seed::STORE_SIDECARS {
        let staged_side = seed::sidecar(staged_db, suffix);
        let final_side = seed::sidecar(final_db, suffix);
        match std::fs::symlink_metadata(&staged_side) {
            Ok(meta) if meta.is_file() => {
                if let Err(error) = std::fs::rename(&staged_side, &final_side) {
                    let error = anyhow::Error::new(error)
                        .context(format!("cannot place {}", final_side.display()));
                    return Err(withdraw(&placed, error));
                }
                placed.push(final_side);
            }
            Ok(_) => {
                let error = anyhow!(
                    "staged sidecar {} is not a regular file",
                    staged_side.display()
                );
                return Err(withdraw(&placed, error));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Err(error) = seed::remove_file_if_present(&final_side) {
                    return Err(withdraw(&placed, error));
                }
            }
            Err(error) => {
                let error = anyhow::Error::new(error)
                    .context(format!("cannot inspect {}", staged_side.display()));
                return Err(withdraw(&placed, error));
            }
        }
    }
    // A seed never replaces: the target was absent when it took the writer lock,
    // and a store that appeared since is not this seed's to overwrite.
    let renamed = match over {
        Over::Nothing => seed::rename_no_replace(staged_db, final_db),
        Over::TheOldStore => std::fs::rename(staged_db, final_db),
    };
    if let Err(error) = renamed {
        let error =
            anyhow::Error::new(error).context(format!("cannot place {}", final_db.display()));
        return Err(withdraw(&placed, error));
    }
    Ok(())
}

/// `error`, after taking back the sidecars already placed; a sidecar that
/// cannot be withdrawn is named on the error.
fn withdraw(placed: &[PathBuf], error: anyhow::Error) -> anyhow::Error {
    let mut error = error;
    for side in placed {
        if let Err(rollback) = seed::remove_file_if_present(side) {
            error = error.context(format!(
                "and {} placed before it could not be withdrawn: {rollback:#}",
                side.display()
            ));
        }
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("devmap-place-staged-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_seed_refused_for_room_is_not_followed_by_a_cold_build() {
        let refusal = |cause: Box<dyn std::error::Error + Send + Sync>| {
            anyhow::Error::new(rusqlite::Error::ToSqlConversionFailure(cause))
                .context("the seed store cannot be opened by this devmap")
        };
        let full = devmap_store::NoRoomForUpgrade::new("main.sqlite", 45, 3 << 30, 1 << 20);
        let source = Path::new("/main/devmap.sqlite");
        let stop = no_room_for_a_seed(source, &refusal(Box::new(full))).expect("the build stops");
        let said = stop.to_string();
        assert!(
            said.contains("/main/devmap.sqlite asks for 3072 MiB"),
            "{said}"
        );
        assert!(said.contains("1 MiB are free"), "{said}");
        assert!(no_room_for_a_seed(source, &refusal("some other refusal".into())).is_none());
    }

    /// A sidecar the staged store does not bring is swept from the final path:
    /// one left there by an earlier store describes another store.
    #[test]
    fn a_staged_store_without_sidecars_sweeps_the_orphans_at_the_final_path() {
        let dir = tmp_dir("no-sidecars");
        let (staged, final_db) = (dir.join("devmap.sqlite.seed-1"), dir.join("devmap.sqlite"));
        std::fs::write(&staged, b"staged store").unwrap();
        for suffix in seed::STORE_SIDECARS {
            std::fs::write(seed::sidecar(&final_db, suffix), b"orphan").unwrap();
        }
        let orphan_resolver_sidecar =
            devmap_store::resolver_snapshot_sidecar_path(&final_db).unwrap();
        std::fs::write(&orphan_resolver_sidecar, b"orphan resolver snapshot").unwrap();

        place_staged(&staged, &final_db, Over::Nothing).unwrap();

        assert_eq!(std::fs::read(&final_db).unwrap(), b"staged store");
        for suffix in seed::STORE_SIDECARS {
            assert!(
                !seed::sidecar(&final_db, suffix).exists(),
                "the orphan {suffix} survived placement"
            );
        }
        assert!(
            !orphan_resolver_sidecar.exists(),
            "orphan resolver-snapshot.bin.zst must be swept on worktree seed placement"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A sidecar the staged store brings replaces the orphan at the final path.
    #[test]
    fn a_staged_sidecar_replaces_the_orphan_at_the_final_path() {
        let dir = tmp_dir("with-csr");
        let (staged, final_db) = (dir.join("devmap.sqlite.seed-1"), dir.join("devmap.sqlite"));
        std::fs::write(&staged, b"staged store").unwrap();
        std::fs::write(seed::sidecar(&staged, ".csr"), b"staged csr").unwrap();
        std::fs::write(seed::sidecar(&final_db, ".csr"), b"orphan").unwrap();

        place_staged(&staged, &final_db, Over::Nothing).unwrap();

        assert_eq!(
            std::fs::read(seed::sidecar(&final_db, ".csr")).unwrap(),
            b"staged csr"
        );
        assert!(!seed::sidecar(&staged, ".csr").exists());
        let _ = std::fs::remove_dir_all(dir);
    }
}
