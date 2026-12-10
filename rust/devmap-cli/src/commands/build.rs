use std::path::PathBuf;

use devmap_extract::collect_project_manifests;
use devmap_resolve::resolver::{
    resolution_reuse_dir_name, ResolutionBudgetUsage, ResolveReuse, ReuseBudgetReceipt,
    ReusedFileResolution,
};
use devmap_resolve::{LimitPolicy, ResolutionLimits, Resolver, UnresolvedClass};
use devmap_store::{current_git_head, GenerationWriteOpts, Store, GENERATION_RETENTION};

use crate::cli::{
    default_root_hint, root_parser, Cli, InventoryFlags, ResolveLimitFlags, StampFlags,
};
use crate::commands::manifest::{
    manifest_json, report_manifest, resolve_graph_output, resolve_map_output,
    write_consumer_artifacts, ManifestOutcome, ManifestRequest,
};
use crate::commands::status::store_status_fields;
use crate::output::{emit_json, ensure_parent};
use crate::progress;
use crate::reporter::ProgressReporter;

#[derive(Clone, clap::Args)]
#[group(id = "Build")]
pub(crate) struct Args {
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
    #[arg(long)]
    pub(crate) affected: Option<String>,
    #[arg(long)]
    pub(crate) deleted: Option<String>,
    /// Force a cold rebuild: ignore the unchanged early-return, re-parse
    /// every source instead of reading the extraction cache, and write a
    /// full generation.
    ///
    /// K4: the Python CLI has exposed `dev map --full` all along, but the
    /// kernel had no way to honour it — the unchanged check and the cache
    /// both applied unconditionally, so the only recovery from a store an
    /// operator distrusted was to delete the database. `--affected` cannot
    /// stand in: it narrows the write, it does not widen the read.
    #[arg(long)]
    pub(crate) full: bool,
    /// Re-derive the validity of every stored edge and unresolved call,
    /// instead of comparing only the files whose freshly resolved rows
    /// disagree with the digest schema 19 recorded beside the previous
    /// generation.
    ///
    /// The cheap half of `--full`. `--full` re-parses every source, which
    /// on a large repository is minutes; this keeps the incremental
    /// extraction and widens only the comparison the *write* makes, which
    /// is the ~200 ms the scoping saves. It is the recovery for a store
    /// whose digests an operator distrusts, and it is what
    /// `digest_scoped_delta.rs` compares the scoped path against.
    ///
    /// `--full` implies it: an empty affected set is the full-rewrite
    /// signal, and a full rewrite never scopes.
    #[arg(long)]
    pub(crate) verify_rows: bool,
    /// Also write `repo_map.json` and `code_graph.json` from the generation
    /// this build leaves current, in this same process.
    ///
    /// The seam ran `build` and then `manifest` as two invocations, which
    /// meant two process launches, two store opens, and — because the
    /// second process cannot see what the first decided — a full
    /// re-serialization of a 22 MB code graph on every tick where nothing
    /// had changed. Fused, the unchanged case is one open and one stat of
    /// each artifact.
    ///
    /// `devmap manifest` stays a command of its own: writing the artifacts
    /// from a store somebody else built is a real request, and a caller
    /// that wants it should not have to run a build to get it.
    #[arg(long, group = "artifact_emit")]
    pub(crate) manifest: bool,
    /// Also write `repo_map.json` from the generation this build leaves
    /// current, without serializing or rewriting `code_graph.json`.
    ///
    /// Keeps the lightweight file/subsystem index current on incremental
    /// builds without paying the cost of regenerating a multi-tens-of-MB
    /// `code_graph.json` on every watcher tick.
    #[arg(long, group = "artifact_emit", conflicts_with = "manifest")]
    pub(crate) repo_map: bool,
    /// Unset, resolved against `path`'s state directory. See
    /// `devmap_extract::paths`.
    #[arg(long, requires = "artifact_emit")]
    pub(crate) output: Option<PathBuf>,
    /// Unset, resolved against `path`'s state directory.
    #[arg(long, requires = "manifest")]
    pub(crate) graph_output: Option<PathBuf>,
    /// Also write the marker-guarded agent guides. See `manifest --guides`.
    #[arg(long, requires = "artifact_emit")]
    pub(crate) guides: bool,
    /// With `--guides`: also append a DevMap block to a hand-written guide.
    /// See `manifest --adopt-guides`.
    #[arg(long, requires = "guides")]
    pub(crate) adopt_guides: bool,
    /// Replace a Python-schema or otherwise foreign repo map / code graph.
    #[arg(long, requires = "artifact_emit", default_value_t = false)]
    pub(crate) force: bool,
    /// Opt-in language-server edges for sites the syntax resolver left
    /// unresolved. Off unless passed. Servers on PATH (rust-analyzer,
    /// gopls, pyright, typescript-language-server) may add
    /// `LanguageServer` / `LanguageServerDispatch` edges; a missing or
    /// hung server is reported as did-not-run and never as zero edges
    /// from a run. Unresolved sites stay in the ledger unless a server
    /// actually names a target inside the repository — there is no
    /// bare-name fallback.
    #[arg(long)]
    pub(crate) lsp: bool,
    /// Start this linked worktree's store from its main checkout's, then
    /// build incrementally. Only when this worktree has no store; the path
    /// must be the worktree's registered main checkout. See `commands::seed`.
    #[arg(long, value_name = "MAIN_CHECKOUT")]
    pub(crate) seed_from: Option<PathBuf>,
    #[command(flatten)]
    pub(crate) stamps: StampFlags,
    #[command(flatten)]
    pub(crate) inventory: InventoryFlags,
    #[command(flatten)]
    pub(crate) resolve_limits: ResolveLimitFlags,
}

/// The refusals by name, as data. `total` is the whole inventory and `shown`
/// how many items follow: the list is a sample capped at [`REFUSAL_SAMPLE`],
/// never presented as the set. A consumer reads this, not the prose on stderr.
fn refusals_json(inventory: &devmap_store::DiscoveryInventory) -> serde_json::Value {
    serde_json::json!({
        "total": inventory.refusals.len(),
        "shown": inventory.refusals.len().min(REFUSAL_SAMPLE),
        "items": inventory
            .refusals
            .iter()
            .take(REFUSAL_SAMPLE)
            .map(|r| serde_json::json!({"path": r.path, "reason": r.reason}))
            .collect::<Vec<_>>(),
    })
}

/// What `build` says about a damaged store: where it is, what was found, that
/// it is left where it is, and the one thing to do.
///
/// A damaged store is reported and left alone. Setting one aside and building
/// again was tried and parked (`docs/devmap/design/auto-quarantine-parked.md`):
/// a store of another worktree was moved because its owner could not be read.
fn damaged_store_refusal(db: &std::path::Path, finding: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!(
        "the devmap store {} is damaged ({finding}), so it is left where it is; if it is yours, \
         move or delete it and run `devmap build` again, and if it is another worktree's, leave \
         it to that worktree",
        db.display()
    )
}

/// `error` as the refusal above when it is SQLite's corruption error, else as it
/// was: whatever page the build died reading, the message names the store.
fn refuse_if_damaged(db: &std::path::Path, error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = error.into();
    if Store::is_database_corrupt(&error) {
        damaged_store_refusal(db, format_args!("{error:#}"))
    } else {
        error
    }
}

pub(crate) fn run(
    cli: &Cli,
    progress: Option<&ProgressReporter>,
    args: &Args,
) -> anyhow::Result<()> {
    let request = BuildRequest {
        cli,
        args,
        emit_output: true,
    };
    run_build(&request, progress).map_err(|error| refuse_if_damaged(&cli.db(), error))
}

/// One build to run: where (`cli`: store, root, output mode), what (`args`),
/// and whether its result is printed.
///
/// The one input of [`run_build`], filled in by every caller, so a build the
/// process starts for itself does not re-enter through argv parsing.
#[derive(Clone, Copy)]
pub(crate) struct BuildRequest<'a> {
    pub(crate) cli: &'a Cli,
    pub(crate) args: &'a Args,
    /// `false` for a build whose outcome is the caller's to report, not stdout's.
    pub(crate) emit_output: bool,
}

impl Args {
    /// The arguments of an incremental `devmap build --manifest` of `root`:
    /// every other flag at its clap default. A staged seed always writes the
    /// consumer artifacts, as `--seed-from` does, so a seeded lane never lacks
    /// a manifest.
    fn incremental(root: &std::path::Path) -> Self {
        Self {
            path: root.to_path_buf(),
            affected: None,
            deleted: None,
            full: false,
            verify_rows: false,
            manifest: true,
            repo_map: false,
            output: None,
            graph_output: None,
            guides: false,
            adopt_guides: false,
            force: false,
            lsp: false,
            seed_from: None,
            stamps: StampFlags::default(),
            inventory: InventoryFlags::default(),
            resolve_limits: ResolveLimitFlags::default(),
        }
    }
}

/// Run a silent incremental build of `root` against a staged seed store
/// (`<db>.seed-<pid>`) before atomic placement, then write its CSR sidecar.
pub(crate) fn build_staged_seed_store(
    staged_db: &std::path::Path,
    root: &std::path::Path,
) -> anyhow::Result<()> {
    let args = Args::incremental(root);
    let staged_cli = Cli {
        db: Some(staged_db.to_path_buf()),
        root: Some(root.to_path_buf()),
        json: false,
        progress: crate::cli::ProgressMode::Never,
        verbose: false,
        no_freshness_walk: false,
        command: crate::cli::Commands::Build(args.clone()),
    };
    let reporter = ProgressReporter::new(crate::cli::ProgressMode::Never, false, false);
    let request = BuildRequest {
        cli: &staged_cli,
        args: &args,
        emit_output: false,
    };
    run_build(&request, Some(&reporter)).map_err(|error| refuse_if_damaged(staged_db, error))?;
    let store = Store::open(staged_db)?;
    store.write_latest_csr_sidecar_strict()?;
    Ok(())
}

fn run_build(
    request: &BuildRequest<'_>,
    progress: Option<&ProgressReporter>,
) -> anyhow::Result<()> {
    let BuildRequest {
        cli,
        args,
        emit_output,
    } = *request;
    let Args {
        // Read through `cli.root_hint()` below, which already falls back to
        // this positional when `--root` is absent. Binding it here as well
        // is what let the two disagree.
        path: _,
        affected: affected_flag,
        deleted,
        full,
        verify_rows,
        manifest: write_manifest,
        repo_map: write_repo_map,
        output,
        graph_output,
        guides,
        adopt_guides,
        force,
        lsp,
        seed_from,
        stamps,
        inventory,
        resolve_limits,
    } = args;
    // `--root` outranks the positional path, for the same reason it
    // does in `paths`: `cli.db()` already resolves the store from
    // `--root`, so reading the repository from `path` made one build
    // name two repositories and abort with "DevMap store belongs to
    // worktree X, not Y" before extracting anything.
    //
    // The hook is the caller that breaks on it. `detach_build` spawns
    // `devmap --root <project> build` from whatever directory the agent
    // happens to be in, with stdout and stderr on /dev/null — so on
    // every edit outside the repository root the rebuild exited 1 into
    // nothing, the lock was taken and released, and the index silently
    // stopped following the tree while every hook still reported
    // success.
    let path = &cli.root_hint();
    let progress = progress.expect("main supplies a build reporter");
    let seed = seed_from
        .as_deref()
        .map(|from| crate::commands::seed::plan(cli, from))
        .transpose()?;
    progress.stage(
        1,
        format_args!("scanning and extracting {}", path.display()),
    );
    ensure_parent(&cli.db())?;
    // Whose store this is comes before the lock. Opening migrates and heals,
    // and the lock file is itself a file created beside the store, so a store
    // of another live worktree is refused from a read that does not create
    // `-wal` or `-shm` when none exists.
    Store::refuse_a_live_foreign_owner_before_open(&cli.db(), path)?;
    // K13: take the cross-process writer lock *before* extraction.
    //
    // There was no such lock, so two builds — or a build and the
    // daemon's drain — raced on SQLite's five-second `busy_timeout`
    // alone and the loser surfaced `database is locked` only at the
    // persist, having already paid for the whole extract and resolve.
    // Taking it first means the loser waits for the winner and then
    // does useful work, or fails immediately with a message naming the
    // pid that holds the store.
    let _writer = progress.timed("writer:wait", || {
        Store::lock_writer_at(&cli.db(), Store::WRITER_LOCK_WAIT)
    })?;
    // A staged `--seed-from` stays off `cli.db()` until this worktree's own
    // generation commits, and always writes consumer artifacts (`repo_map.json`
    // and `code_graph.json`) so a seeded worktree never lacks a manifest (`F2`).
    let mut staged_seed = seed.as_ref().and_then(|seed| seed.stage(cli, progress));
    let include_code_graph = *write_manifest || staged_seed.is_some();
    let emit_artifacts = include_code_graph || *write_repo_map;
    // `build_ms` starts here, once the lock is held, so it means the same on
    // this path as on the daemon's: time spent building, not time spent
    // queued behind another writer (that is the `writer:wait` stage). It ends
    // after the vacuum, below.
    let build_started = std::time::Instant::now();
    let active_db = staged_seed
        .as_ref()
        .map(|s| s.staged_path().to_path_buf())
        .unwrap_or_else(|| cli.db());
    let store = progress.timed("store:open", || Store::open(&active_db))?;
    // Whose store this is comes before whether it is sound, and both are read
    // before anything is written: a store of another live worktree is refused
    // whether it is damaged or not, and a damaged one is never answered
    // "unchanged" nor written to. An owner or an index that cannot be read is a
    // refusal, never a pass.
    store.refuse_a_live_foreign_owner(path)?;
    if let Some(damage) = store.search_index_unreadable()? {
        return Err(damaged_store_refusal(&active_db, damage));
    }
    if let Some(previous) = store.bind_repo_root(path)? {
        progress.note(format_args!(
            "store rebound from {previous:?}, which no longer exists, to {}",
            path.display()
        ));
    }
    // A store this process can only read opens fine — queries need it
    // to — and would otherwise fail at the first write with a bare
    // SQLite code, after paying for the whole scan. Refuse before the
    // scan, in the store's own words.
    if store.is_read_only() {
        anyhow::bail!(
            "devmap store {} is read-only: the file or its directory is not writable \
             by this process, so it can be queried but not rebuilt",
            cli.db().display()
        );
    }
    // Capture the durable queue boundary before discovery.
    //
    // A build that walks the whole tree answers every request queued at
    // or before this instant, whatever that request named — which is
    // the only rule that retires a row naming a *directory*. Taken
    // before the walk, never after: an event that arrives while this
    // build is extracting may describe an edit it did not see, and that
    // row has to survive.
    let build_start = store.pending_watermark()?;

    // K7: refuse an `--affected` path inside a tagged build cache.
    //
    // Discovery no longer walks these directories, so such a path can
    // only mean the caller computed the wrong change set — a watcher or
    // hook that saw cargo write into its own output tree. Failing loud
    // is the point: silently narrowing to nothing, or silently indexing
    // a `.fingerprint/*.json`, is how 1,041 of 2,363 indexed files came
    // to be build artifacts.
    let mut caches = devmap_extract::CacheDirectoryCache::default();
    for candidate in split_csv(affected_flag) {
        match caches.tagged_ancestor(path, &candidate) {
            devmap_extract::CacheVerdict::Inside(cache) => anyhow::bail!(
                "--affected names {candidate}, which is inside {cache} — a build \
                 cache marked with CACHEDIR.TAG. devmap does not index build \
                 caches; drop it from the change set."
            ),
            // Raw command-line input, so this is the one caller that
            // can actually be handed `../x` or `/abs/x`. Such a path
            // cannot be checked for a tagged ancestor at all, and it
            // cannot name a file this build would index either, so
            // failing loud beats narrowing the change set in silence.
            devmap_extract::CacheVerdict::NotRepoRelative(why) => anyhow::bail!(
                "--affected names {candidate}, which {why}. Paths must be \
                 relative to the repository root {}; drop it from the change set.",
                path.display()
            ),
            devmap_extract::CacheVerdict::Unreadable { directory, reason } => anyhow::bail!(
                "--affected names {candidate}, whose cache marker {directory}/CACHEDIR.TAG could not be examined: {reason}"
            ),
            devmap_extract::CacheVerdict::Outside => {}
        }
    }

    // K1(e): drop pending rows no drain could ever process, before
    // deciding anything else. A queue full of paths under a previous
    // location of the repository, directories, and files over the size
    // ceiling held `devmap status` at `is_fresh=false` permanently —
    // and the build, which is the one command that could know better,
    // did not touch the queue at all. This runs on every build
    // including the unchanged early return below, because a store whose
    // sources have not moved is exactly where a stale queue hides.
    let reconciled = progress.timed("pending:reconcile", || store.reconcile_pending_paths(path))?;
    if !reconciled.dropped.is_empty() {
        progress.display.diagnostic(format_args!(
            "  pending queue: dropped {} unprocessable row(s):",
            reconciled.dropped.len()
        ));
        for (dropped, reason) in reconciled.dropped.iter().take(20) {
            progress
                .display
                .diagnostic(format_args!("    {dropped}: {reason}"));
        }
        if reconciled.dropped.len() > 20 {
            progress.display.diagnostic(format_args!(
                "    … and {} more",
                reconciled.dropped.len() - 20
            ));
        }
    }
    if !reconciled.rewritten.is_empty() {
        progress.display.diagnostic(format_args!(
            "  pending queue: normalized {} row(s) to repo-relative paths",
            reconciled.rewritten.len()
        ));
    }

    // Discovery, once, before anything decides whether to extract.
    //
    // The unchanged check below needs only `(path, content_hash)`, and
    // that is a pure function of the bytes discovery already read — so
    // scanning first lets a no-change build answer without paying for
    // an extraction round-trip per file (measured on this repository:
    // 213–254 ms of a ~300 ms no-op scan, every byte of it discarded).
    // `--full` reuses the same scan rather than walking and reading the
    // corpus a second time.
    progress.display.detail("discovering source files");
    let scan_progress = std::sync::Arc::new(devmap_extract::progress::FileProgress::default());
    progress
        .display
        .files("reading", std::sync::Arc::clone(&scan_progress));
    let scanned = progress.timed("scan:read", || {
        devmap_extract::scan_tree_with_progress(path, Some(&scan_progress))
    })?;
    let scan_snapshot = scan_progress.snapshot();
    progress.display.detail("checking content hashes");
    // Under `--json` none of the three listings below is printed: the same
    // facts are in the result as data (`discovery_refusals`, `over_limit_files`)
    // and a consumer must not have to recover them from prose, least of all
    // from a Rust `Debug` rendering. They are for the person at a terminal.
    // Report what discovery refused. A file dropped for being oversized
    // or unreadable used to vanish with no record: `repo_map.json` would
    // say five files while two more existed, and nothing distinguished
    // "not in this repository" from "refused by the indexer". Which
    // skips count as loss is decided by `DiscoverySkipReason::is_refusal`
    // and nowhere else — the daemon reads the same report and must reach
    // the same verdict, and it cannot do that against a copy of the rule.
    let refused: Vec<&(String, devmap_extract::model::DiscoverySkipReason)> =
        scanned.report.refusals().collect();
    if !refused.is_empty() && !cli.json {
        // Both numbers in the header. A bare list of twenty under a
        // count of two hundred is a capped sample presented as the set,
        // which is the one thing this codebase never lets a report do.
        let shown = refused.len().min(REFUSAL_SAMPLE);
        progress.display.diagnostic(format_args!(
            "  discovery refused {} file(s) — these are absent from the graph \
             (showing {shown} of {}):",
            refused.len(),
            refused.len()
        ));
        for (path, reason) in refused.iter().take(REFUSAL_SAMPLE) {
            progress
                .display
                .diagnostic(format_args!("    {path}: {reason:?}"));
        }
        if refused.len() > REFUSAL_SAMPLE {
            progress.display.diagnostic(format_args!(
                "    … and {} more",
                refused.len() - REFUSAL_SAMPLE
            ));
        }
    }
    // Over-limit files, listed apart from the refusals: not coverage loss in
    // the refusal sense, and never retried, but absent from the graph all the
    // same — and a file that grew past the limit used to show up only as a
    // `-1` in the change count, read by everyone as a deletion.
    let over_limit: Vec<(&String, u64, u64)> = scanned.report.over_limit().collect();
    if !over_limit.is_empty() && !cli.json {
        let shown = over_limit.len().min(REFUSAL_SAMPLE);
        progress.display.diagnostic(format_args!(
            "  skipped {} source file(s) over the size limit — these are absent from \
             the graph (showing {shown} of {}):",
            over_limit.len(),
            over_limit.len()
        ));
        for (path, bytes, limit) in over_limit.iter().take(REFUSAL_SAMPLE) {
            progress
                .display
                .diagnostic(format_args!("    {path}: {bytes} bytes (limit {limit})"));
        }
        if over_limit.len() > REFUSAL_SAMPLE {
            progress.display.diagnostic(format_args!(
                "    … and {} more",
                over_limit.len() - REFUSAL_SAMPLE
            ));
        }
    }
    // The build's other walk of the tree, taken here rather than beside
    // the resolver so the warm path below can compare its refusals too.
    // A manifest that broke while no source moved is a change in what
    // this generation could read, and the warm path used to answer
    // "still current" for it.
    let manifests = progress.timed("discovering project manifests", || {
        collect_project_manifests(path)
    })?;
    let manifest_refused: Vec<&(String, devmap_extract::model::DiscoverySkipReason)> = manifests
        .refusals
        .iter()
        .filter(|(manifest, _)| !refused.iter().any(|(path, _)| path == manifest))
        .collect();
    if !manifest_refused.is_empty() && !cli.json {
        let shown = manifest_refused.len().min(REFUSAL_SAMPLE);
        progress.display.diagnostic(format_args!(
            "  {} project manifest(s) could not be read — the module mappings they \
             declare are absent from resolution (showing {shown} of {}):",
            manifest_refused.len(),
            manifest_refused.len()
        ));
        for (path, reason) in manifest_refused.iter().take(REFUSAL_SAMPLE) {
            progress
                .display
                .diagnostic(format_args!("    {path}: {reason:?}"));
        }
        if manifest_refused.len() > REFUSAL_SAMPLE {
            progress.display.diagnostic(format_args!(
                "    … and {} more",
                manifest_refused.len() - REFUSAL_SAMPLE
            ));
        }
    }
    // The inventory, not just its size. `discovery_refused_files` is
    // `COUNT(*)` over these rows once they are persisted, and the
    // daemon's drain carries them forward path by path rather than
    // carrying a number it can only ever raise.
    let discovery_inventory = devmap_store::DiscoveryInventory::of(&scanned.report, &manifests);
    let excluded_by_policy = devmap_store::excluded_by_policy_inventory(&scanned.report);
    let policy_rule_set = devmap_extract::PathPolicy::from_env().rule_set_stamp();
    let refused_count = discovery_inventory.refusals.len();
    let refusals_doc = refusals_json(&discovery_inventory);
    let over_limit_files = discovery_inventory.over_limit_files();

    // B3/SC2: if the tree that was just scanned is byte-for-byte the one
    // already committed, the graph it would produce is the graph that is
    // already stored — the determinism gate guarantees identical inputs
    // give an identical graph. Resolving and analysing it again costs
    // 54% of the build (measured: resolve 2,145 ms + analyze 835 ms of a
    // 5.5 s rebuild on 1,610 files) to arrive at what is already there.
    // This is the case a watcher hits on every tick where nothing
    // relevant changed.
    //
    // "Identical inputs give an identical graph" holds for one kernel,
    // not across two. An upgraded extractor reads the same bytes and
    // produces a different graph — that is what an extraction schema
    // bump *is* — so content hashes alone would report "still current"
    // over a generation this kernel would never have written. Measured
    // on DevCouncil: the first `dev map` after two schema bumps printed
    // "No source changes; generation #412 still current (1,152 files)"
    // while every row in it came from `extract-v23`.
    //
    // The comparison itself is made against the scan rather than
    // against extractions. `ScannedTree::matches_file_hashes` compares
    // the same `(path, content_hash)` pairs the extractions carry —
    // every `Extraction` is built with `source_identity(source)` over the
    // bytes discovery read, and a cached payload is only ever served
    // for a key built from those same bytes and a matching `file_path`
    // — so the verdict is the one extraction would have produced, for
    // the cost of an FNV pass instead of 1,311 store round-trips.
    let previous = progress.timed("scan:previous_hashes", || store.latest_file_hashes())?;
    let file_delta = scanned.file_delta(&previous);
    // The latest generation has to describe *this* root as well as these
    // bytes. A store rebound after the repository moved still holds a
    // generation stamped with the old root, and every reader that walks the
    // tree (`status`'s freshness check, the manifest) resolves against that
    // stamp — so equal hashes there are not "up to date", and the skip
    // would leave the store pointing at a directory that is gone.
    let generation_root_matches = match path.canonicalize() {
        Ok(canonical) => store.latest_repo_root()?.as_deref() == canonical.to_str(),
        Err(_) => false,
    };
    if !*full
        && generation_root_matches
        && !previous.is_empty()
        && previous.len() == scanned.sources.len()
        && store.latest_generation_payload_is_current()?
        // Equal hashes do not make a budget-refused file current: its stored
        // payload is the machine's load at that build, not the file. Falling
        // through re-extracts it; `affected_closure` marks it affected.
        && store.latest_budget_refusals()?.is_none_or(|refused| refused.total == 0)
        // Likewise, a generation resolved with a rung switched off cannot stand
        // in for a real build on an unchanged tree, nor can a real generation
        // satisfy a build invoked with `DEVMAP_DISABLE_RUNG`.
        && Resolver::new().degraded_reason().is_none()
        && store
            .latest_analysis_status()?
            .is_none_or(|status| !previous_resolution_disabled_rung(&status))
    {
        // The refusals as well as the hashes, which is the proof `status`
        // and the drain already ask for. Hashes cover only the files that
        // were read, so a file that became unreadable since the last
        // generation left them equal: this path answered "still current"
        // while `status` answered "rebuild required", and the rebuild it
        // asked for came straight back here.
        let unchanged = file_delta.is_unchanged()
            && discovery_inventory == store.latest_discovery_inventory()?
            && excluded_by_policy == store.latest_excluded_by_policy()?
            && store.latest_policy_rule_set()?.as_deref() == Some(policy_rule_set.as_str());
        if unchanged {
            let file_count = scanned.sources.len();
            progress.stage(
                2,
                format_args!("{} unchanged", progress::count(file_count, "file")),
            );
            let generation = store.latest_generation_id()?.unwrap_or(0);
            // K2: reclaim runs on the warm path too.
            //
            // This return used to jump past prune and vacuum entirely,
            // so a store that had accumulated a large freelist stayed
            // that way through every no-change build — and a no-change
            // build is the common case for a watcher-driven repository.
            // `vacuum_if_needed` declines below the threshold on its
            // own, so the warm path pays nothing when there is nothing
            // to reclaim. Generations are *not* pruned here: no
            // generation was written, so there is nothing new to prune,
            // and pruning on a read-shaped path would delete history a
            // caller did not ask to lose.
            let vacuum = progress.timed("persist:vacuum", || store.vacuum_if_needed())?;
            if vacuum
                .checkpoint
                .is_none_or(|checkpoint| checkpoint.busy != 0)
            {
                progress
                    .display
                    .diagnostic(format_args!("reclaim: {}", reclaim_note(&vacuum)));
            } else {
                progress.note(format_args!("reclaim: {}", reclaim_note(&vacuum)));
            }
            // K1(e2): the unchanged check compared *every* file in the
            // tree against the stored generation and found them equal.
            // That is the same proof a fresh whole-tree build gives —
            // the graph on disk already describes this tree — so the
            // requests queued before this build started are answered,
            // even though no new generation was written. Without this a
            // repository that is already current keeps a stale queue,
            // and `status` reports NOT FRESH indefinitely.
            let retired = store.clear_pending_superseded(
                devmap_store::PendingSupersede::WholeTreeThrough(&build_start),
            )?;
            if !retired.is_empty() {
                progress.note(format_args!(
                    "pending queue: retired {} row(s) the current generation \
                     already answers",
                    retired.len()
                ));
            }
            // Provenance, not a new graph. The hashes above proved this
            // generation still describes the tree; HEAD may have moved
            // (empty commit, identical-tree checkout) while no file
            // did. Leaving the stamp behind is what made `status`
            // report NOT FRESH after a skip that had nothing to do.
            let head = current_git_head(path)
                .unwrap_or_else(|_| devmap_store::UNAVAILABLE_HEAD.to_string());
            store.restamp_latest_head(&head)?;
            let store = if let Some(staged) = staged_seed.take() {
                drop(store);
                staged.commit(progress, true)?
            } else {
                store
            };
            // The artifacts, from the generation this build just
            // proved current. On this path the stamp almost always
            // holds, so nothing is read out of the store and nothing is
            // written — which is the entire saving: `manifest` used to
            // re-serialize a 22 MB code graph here to produce bytes
            // identical to the ones already on disk.
            if emit_artifacts {
                progress.display.detail("checking consumer artifacts");
            }
            let manifest = build_manifest_payload(
                cli,
                progress,
                &store,
                emit_artifacts,
                include_code_graph,
                path,
                &resolve_map_output(output, path),
                &resolve_graph_output(graph_output, path),
                crate::commands::manifest::guide_request(*guides, *adopt_guides),
                *force,
                stamps,
                *inventory,
            )?;
            // The generation this build calls "still current" may be capped.
            // Said here the way the refusals above are: a build that proves
            // nothing changed must not read as complete. Read from the stored
            // gap rows, which carry the sentence the capped build wrote, so the
            // structured counts are not re-derived on this path.
            let kept_cap = store.latest_resolution_budget_gaps()?;
            let kept_cap_json: Vec<serde_json::Value> = kept_cap
                .iter()
                .map(|gap| {
                    serde_json::json!({
                        "limit": gap.path.trim_prefix("resolve:"),
                        "reason": gap.reason,
                        "carried_from_generation": generation,
                    })
                })
                .collect();
            drop(_writer);
            progress.up_to_date(generation, file_count);
            if !emit_output {
                return Ok(());
            }
            if cli.json {
                // Built through `serde_json` and carrying `timings`,
                // like every other build result.
                //
                // This was a hand-written format string with no
                // timings key at all — so the *most frequent* build in
                // the system, the one a watcher runs on almost every
                // tick, was the one build shape a profiler could not
                // see. It is not an empty truth either: this path
                // hashes every file in the tree to prove nothing
                // changed, and it runs the reclaim decision, both of
                // which are already timed stages.
                emit_json(
                    cli,
                    &serde_json::json!({
                            "unchanged": true,
                            "file_progress": { "scan": scan_snapshot, "extraction": null, "delta": file_delta },
                            "files": file_count,
                            // Recomputed by this scan, not carried over: a
                            // build that proves nothing changed has just
                            // re-asked discovery the same question, and the
                            // answer is part of what it proved.
                            "discovery_refused_files": refused_count,
                    "discovery_refusals": refusals_doc,
                            "over_limit_files": over_limit_files,
                            // The kept generation's resolution caps, restated
                            // as the refusals are. Always an array, like every
                            // other build's `resolution_budget`.
                            "resolution_budget": kept_cap_json,
                            "generation": generation,
                            "reclaim": reclaim_note(&vacuum),
                            "timings": progress.timings_json(),
                            "progress_output": progress.display.output_json(),
                            // `null` when `--manifest` was not asked for,
                            // never an empty object: a caller must be able
                            // to tell "not requested" from "wrote nothing".
                            "manifest": manifest.as_ref().map(|manifest| &manifest.json),
                        }),
                )?;
            } else {
                let mut lines = vec![format!(
                    "No source changes; generation #{generation} still current \
                     ({}) in {}.",
                    progress::count(file_count, "file"),
                    progress::duration(progress.started_at.elapsed().as_secs_f64())
                )];
                for gap in &kept_cap {
                    lines.push(format!(
                        "Resolution capped (carried by generation #{generation}): {}",
                        gap.reason
                    ));
                }
                progress.display.summary("Already mapped", &lines);
                progress.display.report_loss();
                if cli.verbose {
                    if let Some(manifest) = &manifest {
                        report_manifest(cli, &manifest.outcome)?;
                    }
                }
                if cli.verbose && !progress.display.enabled() {
                    outln!("  Reclaim: {}", reclaim_note(&vacuum));
                }
            }
            return Ok(());
        }
    }

    // Only now, with the tree known to have moved, is extraction worth
    // its cost.
    //
    // K4: `--full` re-parses rather than consulting the extraction
    // cache. Reading the cache would defeat the point — a cache hit
    // returns the payload this build is trying to reproduce from
    // source, so a "full" rebuild that used it would recommit exactly
    // the rows the operator is asking to replace.
    progress.display.detail(&format!(
        "extracting {}",
        progress::count(scanned.sources.len(), "file")
    ));
    let extraction_progress =
        std::sync::Arc::new(devmap_extract::progress::FileProgress::default());
    progress
        .display
        .files("extracting", std::sync::Arc::clone(&extraction_progress));
    // One token for the whole build: Ctrl-C trips it, and the extraction and
    // its serial budget retry read it. Extraction is the only stage that can
    // run for minutes uninterrupted; past it `settle` hands SIGINT back to
    // exiting the process.
    let interrupt = crate::interrupt::InterruptWatch::install();
    let extractions = progress.timed("extract:files", || {
        if *full {
            let refs: Vec<devmap_extract::FileRef<'_>> = scanned
                .sources
                .iter()
                .map(|(file, source)| devmap_extract::FileRef {
                    path: file.as_str(),
                    source: source.as_str(),
                })
                .collect();
            let (extractions, report) = devmap_extract::extract_all_with_budgets(
                &refs,
                Some(&extraction_progress),
                devmap_extract::ParseBudgets::default(),
                Some(interrupt.cancel().flag()),
            );
            if report.was_cancelled() {
                return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
            }
            Ok(extractions)
        } else {
            devmap_store::extract_scanned_for_generation(
                &store,
                &scanned,
                Some(&extraction_progress),
                Some(interrupt.cancel().flag()),
            )
        }
    })?;
    // A cancel that landed after the last file is still a cancel: nothing has
    // been persisted yet, so stop here rather than write a generation the
    // operator asked not to wait for. `settle` decides that atomically: a
    // SIGINT either got in first (it returns false and we stop) or arrives
    // after and exits the process, so none is acknowledged and then ignored.
    if !interrupt.settle() {
        return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
    }
    let extraction_snapshot = extraction_progress.snapshot();
    // Files the parse budget refused and the serial retry did not recover are
    // committed as parse failures in a generation that is otherwise ordinary,
    // so the graph is smaller than the corpus warrants. Say it here, in the
    // same place `resolution capped:` is said, as well as in the JSON result:
    // the counts are the ones `file_progress.extraction.budget_retry` already
    // carries, so there is no second source of truth to drift from `devmap
    // status`.
    let parse_budget = extraction_snapshot.budget_retry;
    if let Some(line) = parse_budget_diagnostic(&parse_budget) {
        progress.display.diagnostic(format_args!("{line}"));
    }
    // The named list is the failed set, not a sample. It is derived from the
    // same extractions the counter just finished, and a mismatch means the
    // build would publish two answers. Refuse before anything is persisted.
    let parse_failed_files = parse_failed_files_json(&extractions);
    let named_failures = parse_failed_files
        .as_array()
        .map(|rows| rows.len())
        .unwrap_or(0);
    if named_failures != extraction_snapshot.failed {
        anyhow::bail!(
            "extraction.failed is {} but {named_failures} extraction(s) are parse failures; \
             refusing to persist a build whose named failures would not match the count",
            extraction_snapshot.failed
        );
    }
    // The corpus text is dead the moment extraction has consumed it,
    // but it is bound in this scope and would otherwise stay resident
    // through resolve, analyze and persist — the stages that set the
    // peak. It is the one cost the scan-before-extract split would
    // otherwise have added, and it is not hypothetical: measured A/B on
    // scholarlm (4,278 files), holding it cost 23 MiB of peak RSS.
    //
    // `--lsp` is the exception: converting an unresolved call span into
    // an LSP position needs the source bytes, so they are held through
    // the opt-in pass and dropped immediately after. The report has
    // already been turned into `discovery_inventory` beside the scan.
    let devmap_extract::ScannedTree { sources, .. } = scanned;
    let lsp_sources = if *lsp {
        Some(sources)
    } else {
        drop(sources);
        None
    };

    // `affected` narrows what this generation *writes*. Analysis still
    // receives every edge. Handing it only the files just resolved is the
    // measured failure: one edited file produced 433 dead-code candidates
    // instead of 14, because liveness and community detection are global.
    //
    // Files outside the closure are reused from the pre-pass cache when
    // their content hash matches, and only while the cache's generation.json
    // binding names the store's latest generation row (a drain, or a replaced
    // store, unbinds it; no binding resolves every file). The post-pass
    // (package membership, inert values) runs again on the union, so a reused
    // file is not a stale edge list. A miss, a corrupt blob, a budget that the
    // reused files were not charged against, or a previous generation that was
    // itself capped, resolves the file. The unchanged tick returned above and
    // does not read or write this cache.
    // K4: `--full` writes a full generation. An empty affected set *is*
    // the full-rewrite signal to the store, so the closure — whose only
    // job is to narrow the write — is not computed at all.
    let affected = if *full {
        None
    } else {
        progress.timed("affected:closure", || {
            affected_closure(&store, &extractions)
        })?
    };

    let mut resolver = Resolver::new();
    progress.timed("resolver:index", || {
        resolver.index_project_manifests(&manifests);
        resolver.index_extractions(&extractions);
        // After `index_extractions`, which resets the set this extends.
        resolver.mark_go_dirs_incomplete(devmap_extract::go_dirs_with_unindexed_files(
            path,
            extractions.iter().map(|ext| ext.file_path.as_str()),
        ));
        Ok::<(), !>(())
    })?;
    progress.stage(
        2,
        format_args!("resolving {}", progress::count(extractions.len(), "file")),
    );
    let limits: ResolutionLimits = (*resolve_limits).into();
    let disabled_rung = resolver
        .degraded_reason()
        .is_some_and(|reason| reason.contains("DEVMAP_DISABLE_RUNG"));
    let mut loaded = load_resolution_reuse(
        path,
        &store,
        &extractions,
        affected.as_ref(),
        *full,
        *lsp,
        disabled_rung,
        &limits,
    )?;
    for line in &loaded.diagnostics {
        progress.display.diagnostic(format_args!("{line}"));
    }
    let mut outcome =
        resolver.resolve_all_with_limits_reusing(&extractions, limits, &loaded.files)?;
    if reuse_must_fall_back(&loaded.files, loaded.usage.as_ref(), &outcome, &limits) {
        let why = if outcome.result.budget_gaps().is_empty() {
            "reused files were not charged against the budget, and the last full \
             resolve plus this edit can exceed it"
        } else {
            "a budget gap appeared while some files were reused"
        };
        progress.display.diagnostic(format_args!(
            "resolution reuse: {why}, so every file is resolved again"
        ));
        loaded.files.clear();
        outcome = resolver.resolve_all_with_limits_reusing(&extractions, limits, &loaded.files)?;
    }
    let files_resolved = outcome.produced.len();
    let produced = outcome.produced;
    let full_resolve = loaded.files.is_empty();
    let usage = outcome.budget;
    let mut resolution = outcome.result;
    // A budget that degraded candidate lists is said out loud, here and in the
    // JSON result, as well as stored as a coverage gap: a capped graph must not
    // read as a complete one to whoever ran the build.
    let budget_gaps = resolution.budget_gaps();
    for gap in &budget_gaps {
        progress
            .display
            .diagnostic(format_args!("resolution capped: {}", gap.describe()));
    }
    let resolution_budget_json: Vec<serde_json::Value> = budget_gaps
        .iter()
        .map(|gap| {
            serde_json::json!({
                "limit": gap.limit,
                "names_truncated": gap.names_truncated,
                "candidates_dropped": gap.candidates_dropped,
                "names_skipped": gap.names_skipped,
                "sites": gap.sites,
                "sample_names": gap.sample_names,
                "names_total": gap.names_total,
            })
        })
        .collect();
    let mut lsp_report = None;
    if *lsp {
        progress.display.detail("language-server pass (opt-in)");
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let sources_vec = lsp_sources.expect("--lsp retained the scanned sources");
        let sources: std::collections::BTreeMap<String, String> = sources_vec.into_iter().collect();
        let report = progress.timed("resolve:lsp", || {
            Ok::<_, anyhow::Error>(
                devmap_resolve::lsp::enrich_with_language_servers_with_sources(
                    path,
                    &extractions,
                    &sources,
                    &mut resolution,
                    &cancel,
                ),
            )
        })?;
        for line in report.status_lines() {
            progress.display.diagnostic(format_args!("{line}"));
        }
        lsp_report = Some(report);
        drop(sources);
    }
    progress.stage(
        3,
        format_args!(
            "analyzing {}",
            progress::count(resolution.edges.len(), "resolved edge")
        ),
    );
    // The refusal count reaches the analysis, not just stderr. A file
    // discovery turned away has no `Extraction`, so nothing computed
    // from that slice can see it — and the one thing that most needs to
    // is the dead-code pass, because the file never read may hold the
    // only call to a symbol this build is about to call dead. The
    // persisted `AnalysisSummary` carries the degraded status onward, so
    // a later `devmap manifest` reading the store inherits it rather
    // than recomputing a clean answer. The inventory is the one taken
    // beside the scan, manifests included.
    let mut analysis = devmap_analyze::analyze_with_discovery(
        &extractions,
        &resolution,
        discovery_inventory.coverage(),
    );
    // What the resolver knows about its own run and the analysis cannot see: a
    // rung switched off (`DEVMAP_DISABLE_RUNG`) makes a measurement, not a map,
    // and Rust files that carry payloads from before the scope facts abstain.
    // The persisted status says so, so neither can pass as a complete store.
    if let Some(reason) = resolver.degraded_reason() {
        progress.display.diagnostic(format_args!("{reason}"));
        analysis.qualify(&reason);
    }

    let opts = GenerationWriteOpts {
        affected_paths: match (&affected, split_csv(affected_flag)) {
            // `--full` overrides both: an empty list is the
            // full-rewrite signal and must not be narrowed by a stale
            // `--affected` from the caller.
            _ if *full => Vec::new(),
            // An explicit --affected list wins; otherwise use the
            // computed closure. Empty means a full rewrite.
            (_, explicit) if !explicit.is_empty() => explicit,
            (Some(set), _) => set.iter().cloned().collect(),
            (None, _) => Vec::new(),
        },
        deleted_paths: split_csv(deleted),
        // Canonical, so a query process resolves node paths against a
        // real absolute root rather than whatever `.` meant at build time.
        repo_root: path
            .canonicalize()
            .ok()
            .map(|root| root.to_string_lossy().into_owned()),
        build_started: Some(build_started),
        discovery_refusals: Some(discovery_inventory.refusals),
        over_limit: Some(discovery_inventory.over_limit),
        verify_every_row: *verify_rows,
    };
    let head_sha =
        current_git_head(path).unwrap_or_else(|_| devmap_store::UNAVAILABLE_HEAD.to_string());
    progress.stage(
        4,
        format_args!(
            "persisting {} symbols and {} edges",
            analysis.total_symbols, analysis.total_edges
        ),
    );
    // Persistence is timed in four parts rather than one. It is the
    // third-largest phase of a cold build after extraction and
    // resolution (28% on a 4,089-file corpus), but it is larger on an
    // *incremental* build than on a cold one — 2,448 ms against
    // 1,490 ms on this repository — which is backwards on its face and
    // is the visible edge of B3. A single "persisting" span could not
    // say which of the write, the two prunes, or the VACUUM was
    // responsible, and they have nothing in common as fixes.
    //
    // These four sub-phases were the only trustworthy part of the old
    // breakdown: they are measured by `timed`, which brackets its own
    // work, while the top-level stages were shifted by one until K8.
    // An earlier version of this comment called persistence "the
    // largest phase of a build" — that was read off the shifted
    // attribution and was never true.
    // Split by relation, because the phase as one number cannot be
    // acted on: v18 put the edges and the unresolved ledger on validity
    // ranges and left the nodes, the full-text map, the file rows, the
    // dead symbols and the coverage gaps as full per-generation copies,
    // and those have nothing in common as fixes. The store measures the
    // split — the node and full-text inserts are one interleaved loop,
    // so nothing out here can separate them.
    let gen_id = progress.timed_split("persist:write", || {
        store
            .save_generation_timed_with_policy(
                &extractions,
                &resolution,
                &analysis,
                opts,
                &head_sha,
                Some(&excluded_by_policy),
                Some(&policy_rule_set),
            )
            .map(|(gen_id, spent)| {
                let parts = spent
                    .parts()
                    .into_iter()
                    .map(|(label, seconds)| (label.to_string(), seconds))
                    .collect();
                (gen_id, parts)
            })
    })?;
    // The generation is committed. A cache write that fails must not fail it:
    // the next edit resolves every file the cache cannot prove, which is the
    // same graph. The diagnostic carries the error text.
    //
    // Timed as its own sub-phase. It writes one JSON blob per resolved file,
    // 168 MB for this repository's 1,297 files, and as an untimed span it
    // showed up only as 0.9-1.0 s that "persisting" took beyond its parts.
    if disabled_rung {
        // Never write or bind degraded blobs from a `DEVMAP_DISABLE_RUNG` run
        // into the reuse cache; unbind any prior binding so the next build
        // resolves every file cleanly.
        let binding = reuse_binding_path(&reuse_dir(path));
        if let Err(error) = std::fs::remove_file(&binding) {
            if error.kind() != std::io::ErrorKind::NotFound {
                progress.display.diagnostic(format_args!(
                    "resolution reuse: could not unbind reuse cache during degraded build: {error}"
                ));
            }
        }
    } else if let Err(error) = progress.timed("persist:reuse_cache", || {
        persist_resolution_reuse(
            path,
            &store,
            gen_id,
            &extractions,
            &produced,
            full_resolve,
            &limits,
            usage,
        )
    }) {
        progress.display.diagnostic(format_args!(
            "resolution reuse: the generation was committed but the reuse cache was not updated: {error}"
        ));
    }

    // Every generation carries a full carry-forward copy of the
    // repository. Without this the store grows by O(repository size)
    // per build forever (SC1) — the daemon and the CLI both commit
    // generations, so both must bound retention. Reclaim afterwards:
    // deleting rows returns pages to the freelist, not to the
    // filesystem, so a pruned database otherwise never shrinks.
    progress.timed("persist:prune_generations", || {
        store.prune_generations_except_latest(GENERATION_RETENTION)
    })?;
    // After the generations go, drop cached extractions none of the
    // survivors reference (SC7). Order matters: this reads
    // generation_files, so it must see the pruned set.
    progress.timed("persist:prune_extractions", || {
        store.prune_extraction_cache()
    })?;

    // K1(e): the generation is committed, so the queued requests to
    // re-read the files it covers are answered. Leaving them queued made
    // `devmap status` report the store as stale immediately after a
    // successful build, and made the next drain resolve the whole
    // repository again to reproduce rows that already existed.
    // A build narrowed by an explicit `--affected` list read only what
    // it was told to; it cannot claim to have answered anything else.
    let indexed: Vec<String> = extractions
        .iter()
        .map(|extraction| extraction.file_path.clone())
        .collect();
    let narrowed = !*full && !split_csv(affected_flag).is_empty();
    let retired = store.clear_pending_superseded(if narrowed {
        devmap_store::PendingSupersede::IndexedPathsThrough(&indexed, &build_start)
    } else {
        devmap_store::PendingSupersede::WholeTreeThrough(&build_start)
    })?;
    if !retired.is_empty() {
        progress.note(format_args!(
            "pending queue: retired {} row(s) this generation supersedes",
            retired.len()
        ));
    }
    let vacuum = progress.timed("persist:vacuum", || store.vacuum_if_needed())?;
    // The history row was written inside the save transaction, before the
    // commit and the prunes above. Close its `build_ms` over the whole locked
    // build. The value already stored is a true lower bound, so a failure here
    // is said and the build still succeeds.
    if let Err(error) = store.finalize_build_ms(gen_id, build_started) {
        progress.display.diagnostic(format_args!(
            "build_history: could not extend build_ms over the prunes and vacuum: {error:#}"
        ));
    }
    // Report what the reclaim decided, not just how long it took. A
    // decline and a reclaim-that-reclaimed-nothing both take ~0 ms and
    // leave the same file behind, so the duration alone cannot tell a
    // healthy store from one growing without bound.
    if vacuum
        .checkpoint
        .is_none_or(|checkpoint| checkpoint.busy != 0)
    {
        progress
            .display
            .diagnostic(format_args!("reclaim: {}", reclaim_note(&vacuum)));
    } else {
        progress.note(format_args!("reclaim: {}", reclaim_note(&vacuum)));
    }

    // SC18: report the tiers separately. One undifferentiated count
    // made 380k structurally-unresolvable calls — language builtins,
    // runtime-supplied globals, values the calling function declares
    // itself, and names an import proves are outside the corpus —
    // indistinguishable from the failures that indicate a real defect.
    // Only `unattributed` is worth acting on.
    let mut builtin_calls = 0usize;
    let mut host_global_calls = 0usize;
    let mut local_binding_calls = 0usize;
    let mut external_calls = 0usize;
    let mut uninferred_receiver_calls = 0usize;
    let mut unresolved_member_calls = 0usize;
    let mut no_namesake_calls = 0usize;
    let mut module_path_calls = 0usize;
    let mut unattributed_calls = 0usize;
    for reference in &resolution.unresolved {
        match reference.class {
            UnresolvedClass::Builtin => builtin_calls += 1,
            UnresolvedClass::HostGlobal { .. } => host_global_calls += 1,
            UnresolvedClass::LocalBinding => local_binding_calls += 1,
            UnresolvedClass::External { .. } => external_calls += 1,
            UnresolvedClass::UninferredReceiver => uninferred_receiver_calls += 1,
            UnresolvedClass::UnresolvedMember => unresolved_member_calls += 1,
            UnresolvedClass::NoNamesake => no_namesake_calls += 1,
            UnresolvedClass::ModulePath => module_path_calls += 1,
            UnresolvedClass::Unresolved => unattributed_calls += 1,
        }
    }

    let store = if let Some(staged) = staged_seed.take() {
        // The staged store holds this lane's own generation, so its CSR is
        // written from it, strictly, before placement; the donor's would be
        // another generation.
        store.write_latest_csr_sidecar_strict()?;
        drop(store);
        staged.commit(progress, false)?
    } else {
        store
    };
    if emit_artifacts {
        progress.stage(5, "writing consumer artifacts");
    }
    let manifest = build_manifest_payload(
        cli,
        progress,
        &store,
        emit_artifacts,
        include_code_graph,
        path,
        &resolve_map_output(output, path),
        &resolve_graph_output(graph_output, path),
        crate::commands::manifest::guide_request(*guides, *adopt_guides),
        *force,
        stamps,
        *inventory,
    )?;
    drop(_writer);
    progress.complete(gen_id);
    if !emit_output {
        return Ok(());
    }
    if cli.json {
        let mut result = serde_json::json!({
                "generation_id": gen_id,
                "file_progress": { "scan": scan_snapshot, "extraction": extraction_snapshot, "delta": file_delta },
                "files_indexed": analysis.total_files,
                "files_resolved": files_resolved,
                // Its own number, never folded into the parse-failure
                // count: a refused file is fixed by making it smaller or
                // readable, a parse failure by a grammar, and an operator
                // reading one total cannot tell which they have.
                "discovery_refused_files": refused_count,
                "discovery_refusals": refusals_doc,
                // Path, bytes and limit for each: what the graph is missing
                // and why, which a count alone cannot tell an agent.
                "over_limit_files": over_limit_files,
                "symbols": analysis.total_symbols,
                "edges": analysis.total_edges,
                "dead_candidates": analysis.dead_symbols.iter().filter(|d| !d.is_exempt).count(),
                "communities": analysis.communities.len(),
                "unresolved_calls": analysis.unresolved_calls,
                "unresolved_builtin": builtin_calls,
                "unresolved_host_global": host_global_calls,
                "unresolved_local_binding": local_binding_calls,
                "unresolved_external": external_calls,
                "unresolved_uninferred_receiver": uninferred_receiver_calls,
                "unresolved_member": unresolved_member_calls,
                "unresolved_no_namesake": no_namesake_calls,
                "unresolved_module_path": module_path_calls,
                "unresolved_unattributed": unattributed_calls,
                // The arithmetic over the counters above, done
                // once and published, rather than left to a reader who
                // will not do it. `net` excludes the misses that are
                // explained — a language builtin, a runtime global, a
                // name an import proves is outside the corpus, a bare
                // name with no corpus namesake, or a local module path —
                // and is the figure worth ratcheting.
                "resolution_rate": analysis.resolution_rate,
                // The per-stage breakdown, so a caller profiling a slow
                // build reads it from the result rather than scraping
                // the human progress lines off stderr.
                "timings": progress.timings_json(),
                "progress_output": progress.display.output_json(),
                // `null` when `--lsp` was not asked for: a caller must
                // tell "not requested" from "ran and added zero edges".
                "lsp": lsp_report.as_ref().map(|report| {
                    serde_json::json!({
                        "edges_added": report.edges_added,
                        "sites_resolved": report.sites_resolved,
                        "sites_left_unresolved": report.sites_left_unresolved,
                        "servers": report.servers.iter().map(lsp_server_json).collect::<Vec<_>>(),
                    })
                }),
                "manifest": manifest.as_ref().map(|manifest| &manifest.json),
        });
        // One entry per exceeded resolution budget; empty when none was. Set
        // after the literal, which is already at the macro's recursion limit.
        result["resolution_budget"] = serde_json::Value::Array(resolution_budget_json);
        // The parse-budget outcome of this build's extraction, top level so a
        // caller need not know the `file_progress` nesting. `still_refused >
        // 0` means the generation is committed but incomplete. Absent on the
        // `unchanged` early return, which extracts nothing.
        result["parse_budget"] = parse_budget_json(&parse_budget);
        // Every file counted in `file_progress.extraction.failed`, in
        // extraction order. An empty array when the count is zero, so a
        // reader can tell "none failed" from "this build did not say".
        // Absent on the unchanged early return, which extracts nothing.
        result["parse_failed_files"] = parse_failed_files;
        emit_json(cli, &result)?;
    } else {
        let mut summary = vec![
            format!(
                "Built generation #{gen_id} · {} · {} · {} · {}",
                progress::count(analysis.total_files, "file"),
                progress::count(analysis.total_symbols, "symbol"),
                progress::count(analysis.total_edges, "edge"),
                progress::duration(progress.started_at.elapsed().as_secs_f64())
            ),
            format!(
                "  Changes: +{} ~{} -{}{} · {} unchanged · {} cached",
                file_delta.added,
                file_delta.changed,
                file_delta.removed,
                if file_delta.over_limit > 0 {
                    format!(" · {} skipped: over limit", file_delta.over_limit)
                } else {
                    String::new()
                },
                file_delta.unchanged,
                extraction_snapshot.cache_hits
            ),
            format!(
                "  Resolved {files_resolved} of {}",
                progress::count(extractions.len(), "file")
            ),
        ];
        if extraction_snapshot.failed > 0 {
            summary.push(format!(
                "  Parse failed: {} file(s), each named with its outcome",
                extraction_snapshot.failed
            ));
        }
        if refused_count > 0 {
            summary.push(format!(
                "    of which refused: {refused_count} \
                 (recorded as lost coverage, not parsed)"
            ));
        }
        if !over_limit_files.is_empty() {
            summary.push(format!(
                "  Skipped: {} source file(s) over the size limit (listed in \
                 status coverage_gaps.over_limit, not parsed)",
                over_limit_files.len()
            ));
        }
        if !cli.verbose
            && (unattributed_calls > 0
                || uninferred_receiver_calls > 0
                || unresolved_member_calls > 0)
        {
            summary.extend(unresolved_summary(
                unattributed_calls,
                uninferred_receiver_calls,
                unresolved_member_calls,
            ));
        }
        progress.display.summary("Map ready", &summary);
        progress.display.report_loss();
        if cli.verbose {
            outln!("  Files indexed: {}", analysis.total_files);
        }
        if cli.verbose {
            outln!("  Symbols extracted: {}", analysis.total_symbols);
            outln!("  Edges resolved: {}", analysis.total_edges);
            // R5: a call we could not attribute is reported, not dropped.
            outln!("  Unresolved calls: {}", analysis.unresolved_calls);
            print_resolution_rate(&analysis.resolution_rate);
            outln!("    language builtins:  {builtin_calls}");
            outln!("    host globals:       {host_global_calls}");
            outln!("    local bindings:     {local_binding_calls}");
            outln!("    external imports:   {external_calls}");
            outln!("    uninferred receiver:{uninferred_receiver_calls}");
            outln!("    unresolved member:  {unresolved_member_calls}");
            outln!("    no namesake:        {no_namesake_calls}");
            outln!("    module path:        {module_path_calls}");
            outln!("    unattributed:       {unattributed_calls}");
            if let Some(manifest) = &manifest {
                report_manifest(cli, &manifest.outcome)?;
            }
        }
    }
    // The answer is out and this process exits next. Freeing the build's
    // heap graph one allocation at a time is what a caller waiting on the
    // exit was waiting for: a teardown probe on DevCouncil (1,310 files)
    // timed the drops after the JSON line at `resolution` 48–598 ms,
    // `extractions` 14–304 ms and the resolver index 12–67 ms (min–max,
    // nine edits, loaded host), against 1–19 ms for closing the store.
    // These four own memory and nothing else — no file, lock, thread or
    // `Drop` with an effect — so the OS reclaims them at exit instead.
    // The store still drops normally: closing it releases its locks and
    // checkpoints the WAL. A/B and probe in docs/archive/devmap/BENCHMARK_HARDENING_AUDIT.md.
    std::mem::forget((resolution, resolver, extractions, analysis));
    Ok(())
}

/// One line describing what a reclaim decided, did, and whether it landed.
///
/// K2: the reclaim note used to report the decision and the page accounting and
/// stop there, while `vacuum_if_needed` discarded its checkpoint result with
/// `let _ =`. In WAL mode that checkpoint is what moves a truncation from the
/// log into the file, so "reclaimed 50,000 pages" and "reclaimed 50,000 pages
/// and the file is exactly as large as it was" printed identically — which is
/// how a store sat at 295 MB across eight builds that each reported success.
/// One language server's row in the build report's `lsp.servers`.
///
/// A function rather than part of the `json!` literal around it: that literal
/// is deep enough that one more field reaches the macro's recursion limit.
fn lsp_server_json(server: &devmap_resolve::lsp::LspServerStatus) -> serde_json::Value {
    serde_json::json!({
        "binary": server.binary,
        "version": server.version,
        "ran": server.ran,
        "did_not_run": server.did_not_run.as_ref().map(|reason| reason.label()),
        // Why a server that started and exited did: the last of its stderr,
        // bounded and redacted. `null` for every other outcome.
        "stderr_tail": server.did_not_run.as_ref().and_then(|reason| reason.stderr_tail()),
        // `true` when the server's stderr pipe had not closed by the time the
        // wait for it ran out: `stderr_tail` is then what had arrived, not all
        // of it. `null` when the outcome carries no tail.
        "stderr_tail_incomplete": server
            .did_not_run
            .as_ref()
            .and_then(|reason| reason.stderr_complete())
            .map(|complete| !complete),
        // Bytes the server wrote that `stderr_tail` does not carry: dropped to
        // stay inside the cap, or the cut first line discarded. A server that
        // wrote one very long line has `stderr_tail: null` and a count here.
        "stderr_bytes_not_shown": server
            .did_not_run
            .as_ref()
            .and_then(|reason| reason.stderr_not_shown()),
        "files_considered": server.files_considered,
        "files_finished": server.files_finished,
        "edges_added": server.edges_added,
        // What the pass dropped rather than turned into an edge or an
        // abstention, so "ran and found nothing" reads apart from "ran and
        // threw its answers away".
        "sites_without_position": server.sites_without_position,
        "files_unaddressable": server.files_unaddressable,
        "locations_undecodable": server.locations_undecodable,
        "locations_outside_repo": server.locations_outside_repo,
    })
}

/// The line a build prints when files stayed refused for parse budget, or
/// `None` when none did, so a healthy build prints nothing.
fn parse_budget_diagnostic(counts: &devmap_extract::progress::BudgetRetryCounts) -> Option<String> {
    (counts.still_refused > 0).then(|| {
        // Only what the counts show. The build records nothing about CPU
        // starvation or process priority, and a normal-priority host also
        // refuses a pathological file, so no cause or remedy is named: the
        // reader is sent to `devmap status`, which lists the refused paths
        // and the reason each carries.
        let mut line = format!(
            "parse budget: {} file(s) refused after {} serial retries ({} not retried); the graph \
             is incomplete, see `devmap status` budget_refused",
            counts.still_refused, counts.retried, counts.not_retried
        );
        // A cancelled build returns `BuildCancelled` before this line is
        // printed, so a retry phase that stopped early here hit its deadline.
        if counts.not_retried > 0 {
            line.push_str(&format!(
                "; the serial retry phase reached its deadline before {} of them",
                counts.not_retried
            ));
        }
        line
    })
}

/// The top-level `parse_budget` key of a build's JSON result: the counts of
/// `file_progress.extraction.budget_retry`, unchanged.
/// One object per extraction that [`devmap_extract::Extraction::is_parse_failure`]
/// counts, in extraction order. The outcome is always `"failed"`: partial,
/// fallback, and skipped parses are not in this list.
fn parse_failed_files_json(extractions: &[devmap_extract::Extraction]) -> serde_json::Value {
    let rows = extractions
        .iter()
        .filter_map(|ext| {
            if !ext.is_parse_failure() {
                return None;
            }
            let devmap_extract::ParseOutcome::Failed { reason } = &ext.parse_outcome else {
                return None;
            };
            Some(serde_json::json!({
                "path": ext.file_path,
                "outcome": "failed",
                "reason": reason,
            }))
        })
        .collect();
    serde_json::Value::Array(rows)
}

fn parse_budget_json(counts: &devmap_extract::progress::BudgetRetryCounts) -> serde_json::Value {
    serde_json::json!({
        "refused": counts.refused,
        "retried": counts.retried,
        "recovered": counts.recovered,
        "not_retried": counts.not_retried,
        "still_refused": counts.still_refused,
    })
}

fn reclaim_note(vacuum: &devmap_store::VacuumOutcome) -> String {
    let base = format!(
        "{} freed {} page(s) at {:.1}% free ({} of {} pages)",
        vacuum.action,
        vacuum.pages_freed,
        vacuum.freelist_ratio() * 100.0,
        vacuum.freelist_before,
        vacuum.page_count_before,
    );
    match vacuum.checkpoint {
        None => format!("{base}; WAL checkpoint could not be run — freed pages stay in the log"),
        Some(checkpoint) if checkpoint.busy != 0 => format!(
            "{base}; WAL checkpoint busy after the {:?} fallback ({} of {} frames) — \
             a reader is pinning the log, so the file has not shrunk yet",
            checkpoint.mode, checkpoint.checkpointed_frames, checkpoint.log_frames
        ),
        Some(checkpoint) => format!(
            "{base}; WAL {:?} checkpoint folded {} of {} frames back",
            checkpoint.mode, checkpoint.checkpointed_frames, checkpoint.log_frames
        ),
    }
}

/// How many refused paths a build names on stderr before eliding the rest.
///
/// A sample, and said to be one: the header carries `shown` and the true total
/// so a reader can never mistake the list for the set. See
/// `StoreStatus::quarantined_paths`, which caps the same way for the same
/// reason.
const REFUSAL_SAMPLE: usize = 20;

/// The `--manifest` half of a build: the artifacts and the store's own status,
/// as one JSON object, or `None` when the build was not asked to write them.
///
/// Both are computed from the store this build already has open. That is the
/// whole point of the flag: the seam used to run `build`, then `manifest`, then
/// `status` — three processes, three store opens — to answer one question about
/// one generation.
struct BuildManifestPayload {
    json: serde_json::Value,
    outcome: ManifestOutcome,
}

#[allow(clippy::too_many_arguments)]
fn build_manifest_payload(
    cli: &Cli,
    progress: &crate::reporter::ProgressReporter,
    store: &Store,
    enabled: bool,
    include_code_graph: bool,
    path: &std::path::Path,
    output: &std::path::Path,
    graph_output: &std::path::Path,
    guides: Option<devmap_query::guides::HandWrittenGuides>,
    force: bool,
    stamps: &StampFlags,
    inventory: InventoryFlags,
) -> anyhow::Result<Option<BuildManifestPayload>> {
    if !enabled {
        return Ok(None);
    }
    let outcome = write_consumer_artifacts(
        store,
        ManifestRequest {
            progress: Some(progress),
            path,
            db: &cli.db(),
            output,
            graph_output,
            compact_graph_output: None,
            include_code_graph,
            force,
            stamps,
            inventory: inventory.into(),
            guides,
        },
    )?;
    let mut payload = manifest_json(&outcome);
    // The store's own view, so a caller does not need a third process to learn
    // whether the generation it just built is fresh, degraded or backed up
    // behind a pending queue.
    payload["status"] =
        serde_json::Value::Object(progress.timed("artifacts:store_status", || {
            store_status_fields(store, &cli.db())
        })?);
    Ok(Some(BuildManifestPayload {
        json: payload,
        outcome,
    }))
}

const REUSE_BLOB_MAX_BYTES: u64 = 32 * 1024 * 1024;

struct LoadedReuse {
    files: std::collections::BTreeMap<String, ReusedFileResolution>,
    usage: Option<ResolutionBudgetUsage>,
    diagnostics: Vec<String>,
}

fn reuse_dir(repo: &std::path::Path) -> std::path::PathBuf {
    devmap_extract::paths::state_dir(repo).join(resolution_reuse_dir_name())
}

fn reuse_blob_stem(file_path: &str) -> String {
    crate::sha256::sha256_hex(file_path.as_bytes())
}

/// A reuse blob's file name: its JSON in a checksummed zstd frame.
const REUSE_BLOB_SUFFIX: &str = ".json.zst";

fn reuse_blob_path(dir: &std::path::Path, file_path: &str) -> std::path::PathBuf {
    dir.join(format!("{}{REUSE_BLOB_SUFFIX}", reuse_blob_stem(file_path)))
}

fn limits_match(receipt: &ReuseBudgetReceipt, limits: &ResolutionLimits) -> bool {
    receipt.candidate_visits == limits.candidate_visits
        && receipt.retained_candidate_bytes == limits.retained_candidate_bytes
        && receipt.ambiguity_evidence_bytes == limits.ambiguity_evidence_bytes
        && receipt.degraded_candidates == limits.degraded_candidates
        && receipt.refuse == matches!(limits.on_exceed, LimitPolicy::Refuse)
}

fn previous_resolution_was_capped(status: &devmap_analyze::AnalysisStatus) -> bool {
    match status {
        devmap_analyze::AnalysisStatus::Partial { reason } => {
            reason.contains("resolution was capped by a budget")
        }
        _ => false,
    }
}

fn previous_resolution_disabled_rung(status: &devmap_analyze::AnalysisStatus) -> bool {
    match status {
        devmap_analyze::AnalysisStatus::Partial { reason } => {
            reason.contains("DEVMAP_DISABLE_RUNG")
        }
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn load_resolution_reuse(
    repo: &std::path::Path,
    store: &Store,
    extractions: &[devmap_extract::model::Extraction],
    affected: Option<&std::collections::BTreeSet<String>>,
    full: bool,
    lsp: bool,
    disabled_rung: bool,
    limits: &ResolutionLimits,
) -> anyhow::Result<LoadedReuse> {
    let mut loaded = LoadedReuse {
        files: std::collections::BTreeMap::new(),
        usage: None,
        diagnostics: Vec::new(),
    };
    // `--full`, `--lsp`, a cold build, and an empty closure all resolve
    // every file. The empty closure is not the unchanged tick: that one
    // returned before resolve and must not touch this directory.
    let Some(affected) = affected.filter(|set| !set.is_empty() && !full && !lsp) else {
        return Ok(loaded);
    };
    if disabled_rung {
        loaded.diagnostics.push(
            "resolution reuse: build runs with DEVMAP_DISABLE_RUNG, so every file is resolved"
                .to_string(),
        );
        return Ok(loaded);
    }
    if store.latest_analysis_status()?.is_some_and(|status| {
        previous_resolution_was_capped(&status) || previous_resolution_disabled_rung(&status)
    }) {
        loaded.diagnostics.push(
            "resolution reuse: previous generation was capped or degraded, so every file is resolved"
                .to_string(),
        );
        return Ok(loaded);
    }
    let dir = reuse_dir(repo);
    if let Err(why) = check_reuse_binding(&dir, store) {
        loaded.diagnostics.push(format!(
            "resolution reuse: the cache is not bound to the store's latest generation ({why}), so every file is resolved"
        ));
        return Ok(loaded);
    }
    let receipt_path = dir.join("budget.json");
    let receipt_bytes = match std::fs::read(&receipt_path) {
        Ok(bytes) => bytes,
        Err(error) => {
            loaded.diagnostics.push(format!(
                "resolution reuse: could not read {}: {error}",
                receipt_path.display()
            ));
            return Ok(loaded);
        }
    };
    if receipt_bytes.len() as u64 > REUSE_BLOB_MAX_BYTES {
        loaded.diagnostics.push(format!(
            "resolution reuse: {} is {} bytes, over the {} byte cap, so every file is resolved",
            receipt_path.display(),
            receipt_bytes.len(),
            REUSE_BLOB_MAX_BYTES
        ));
        return Ok(loaded);
    }
    let receipt: ReuseBudgetReceipt = match serde_json::from_slice(&receipt_bytes) {
        Ok(receipt) => receipt,
        Err(error) => {
            loaded.diagnostics.push(format!(
                "resolution reuse: {} is not a budget receipt: {error}",
                receipt_path.display()
            ));
            return Ok(loaded);
        }
    };
    if !limits_match(&receipt, limits) {
        loaded.diagnostics.push(format!(
            "resolution reuse: budget receipt at {} was written under different limits, so every file is resolved",
            receipt_path.display()
        ));
        return Ok(loaded);
    }
    loaded.usage = Some(receipt.usage);
    for extraction in extractions {
        if affected.contains(&extraction.file_path) {
            continue;
        }
        match read_reuse_blob(&dir, &extraction.file_path, extraction.content_hash) {
            Ok(file) => {
                loaded.files.insert(extraction.file_path.clone(), file);
            }
            Err(error) => loaded.diagnostics.push(format!(
                "resolution reuse: {} is a miss: {error}",
                extraction.file_path
            )),
        }
    }
    Ok(loaded)
}

/// Which generation row the blobs in a reuse directory were resolved for, as
/// `(generation_id, created_at)`. The blobs are keyed by content hash alone, so
/// nothing else says that the resolutions they hold still describe the store's
/// latest generation: another writer (the daemon's drain) may have committed a
/// generation since, and a blob for a file that did not change then is stale
/// whenever that generation added or removed a definition the file mentions.
///
/// The pair names a row, not a path. A store seeded from a donor carries the
/// donor's row, so a donor's binding stays valid in the copy (and in a copy of
/// the reuse directory), while a drain (new id) or a replaced store (another
/// `created_at` under a recycled id) is refused.
fn reuse_binding_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(devmap_store::seed::REUSE_BINDING_FILE)
}

/// `Ok` only when the binding is present, readable, and names the store's
/// latest generation row. Every other state is an `Err` carrying the reason:
/// the cache is then not read at all.
fn check_reuse_binding(dir: &std::path::Path, store: &Store) -> Result<(), String> {
    let path = reuse_binding_path(dir);
    let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} is over the {REUSE_BLOB_MAX_BYTES} byte cap",
            path.display()
        ));
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("{} is not a binding: {error}", path.display()))?;
    let bound_generation = value["generation_id"]
        .as_u64()
        .ok_or_else(|| format!("{} names no generation", path.display()))?;
    // Compared as bits: a decimal float read back through serde_json can land
    // one ULP away from the value written, which would refuse a valid binding.
    let bound_bits = value["created_at_bits"]
        .as_u64()
        .ok_or_else(|| format!("{} names no creation time", path.display()))?;
    let latest = store
        .latest_generation_identity()
        .map_err(|error| format!("could not read the latest generation: {error}"))?;
    match latest {
        Some((id, created))
            if u64::from(id) == bound_generation && created.to_bits() == bound_bits =>
        {
            Ok(())
        }
        Some((id, created)) => Err(format!(
            "written for generation {bound_generation} created at {} (bits {bound_bits:#x}), the store is at generation {id} created at {created} (bits {:#x})",
            f64::from_bits(bound_bits),
            created.to_bits()
        )),
        None => Err(format!(
            "written for generation {bound_generation}, the store has none"
        )),
    }
}

/// Bind the directory to `generation_id`, but only while that is still the
/// store's latest generation. A writer that committed after this build's own
/// commit leaves the blobs describing a generation that is no longer latest, so
/// the binding is removed rather than written and the reason is returned: a
/// missing binding is a refusal to reuse, never a pass.
fn bind_reuse_cache(
    dir: &std::path::Path,
    store: &Store,
    generation_id: u32,
) -> Result<(), String> {
    let path = reuse_binding_path(dir);
    let latest = store
        .latest_generation_identity()
        .map_err(|error| format!("could not read the latest generation: {error}"));
    let withdrawn = match latest {
        Ok(Some((id, created_at))) if id == generation_id => {
            let bytes = serde_json::to_vec(&serde_json::json!({
                "generation_id": id,
                "created_at_bits": created_at.to_bits(),
                // Human-readable only; never compared.
                "created_at": created_at,
            }))
            .map_err(|error| format!("could not encode the binding: {error}"))?;
            return write_atomic(&path, &bytes)
                .map_err(|error| format!("could not write the binding: {error}"));
        }
        Ok(Some((id, _))) => format!(
            "the store is at generation {id}, not this build's generation {generation_id}, so the reuse cache is left unbound"
        ),
        Ok(None) => "the store has no generation, so the reuse cache is left unbound".to_string(),
        Err(error) => format!("{error}, so the reuse cache is left unbound"),
    };
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(format!(
                "{withdrawn}; the stale binding could not be removed: {error}"
            ))
        }
    }
    Err(withdrawn)
}

fn read_reuse_blob(
    dir: &std::path::Path,
    file_path: &str,
    content_hash: u64,
) -> Result<ReusedFileResolution, String> {
    let path = reuse_blob_path(dir, file_path);
    let meta = std::fs::metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a file", path.display()));
    }
    if meta.len() > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} is {} bytes, over the {} byte cap",
            path.display(),
            meta.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let bytes = std::fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} is {} bytes, over the {} byte cap",
            path.display(),
            bytes.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    // The frame declares its size and the codec refuses one over its own cap
    // before allocating; the reuse cap is the tighter bound, checked on what
    // the frame actually held.
    let json = devmap_store::inflate_json_frame(&bytes, &path.display().to_string())?;
    if json.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{} decompresses to {} bytes, over the {} byte cap",
            path.display(),
            json.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let parsed: ReusedFileResolution =
        serde_json::from_str(&json).map_err(|error| format!("{}: {error}", path.display()))?;
    if parsed.content_hash != content_hash {
        return Err(format!(
            "{} content hash {:x} does not match the file {:x}",
            path.display(),
            parsed.content_hash,
            content_hash
        ));
    }
    Ok(parsed)
}

fn reuse_must_fall_back(
    reused: &std::collections::BTreeMap<String, ReusedFileResolution>,
    saved: Option<&ResolutionBudgetUsage>,
    outcome: &ResolveReuse,
    limits: &ResolutionLimits,
) -> bool {
    if reused.is_empty() {
        return false;
    }
    // A gap on the subset, or no record of what the last full resolve charged,
    // is not comparable to a cold resolve. The same is true when the sum of
    // the two can exceed a budget: reused files were not charged this pass.
    let Some(saved) = saved else {
        return true;
    };
    if !outcome.result.budget_gaps().is_empty() {
        return true;
    }
    saved.visits.saturating_add(outcome.budget.visits) > limits.candidate_visits
        || saved
            .retained_bytes
            .saturating_add(outcome.budget.retained_bytes)
            > limits.retained_candidate_bytes
        || saved
            .evidence_bytes
            .saturating_add(outcome.budget.evidence_bytes)
            > limits.ambiguity_evidence_bytes
}

#[allow(clippy::too_many_arguments)]
fn persist_resolution_reuse(
    repo: &std::path::Path,
    store: &Store,
    generation_id: u32,
    extractions: &[devmap_extract::model::Extraction],
    produced: &std::collections::BTreeMap<String, ReusedFileResolution>,
    full_resolve: bool,
    limits: &ResolutionLimits,
    usage: ResolutionBudgetUsage,
) -> Result<(), String> {
    let dir = reuse_dir(repo);
    std::fs::create_dir_all(&dir)
        .map_err(|error| format!("could not create {}: {error}", dir.display()))?;
    // The blobs below are about to describe `generation_id`; until the binding
    // says so again they describe nothing the next build may trust.
    match std::fs::remove_file(reuse_binding_path(&dir)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not unbind the reuse cache: {error}")),
    }
    let mut failures = Vec::new();
    for (file_path, file) in produced {
        if let Err(error) = write_reuse_blob(&dir, file_path, file) {
            failures.push(error);
        }
    }
    if !failures.is_empty() {
        return Err(failures.join("; "));
    }
    if full_resolve {
        let receipt = ReuseBudgetReceipt {
            candidate_visits: limits.candidate_visits,
            retained_candidate_bytes: limits.retained_candidate_bytes,
            ambiguity_evidence_bytes: limits.ambiguity_evidence_bytes,
            degraded_candidates: limits.degraded_candidates,
            refuse: matches!(limits.on_exceed, LimitPolicy::Refuse),
            usage,
        };
        let bytes = serde_json::to_vec(&receipt)
            .map_err(|error| format!("could not encode the budget receipt: {error}"))?;
        write_atomic(&dir.join("budget.json"), &bytes)
            .map_err(|error| format!("could not write the budget receipt: {error}"))?;
    }
    prune_reuse_blobs(&dir, extractions)
        .map_err(|error| format!("could not prune stale reuse blobs: {error}"))?;
    bind_reuse_cache(&dir, store, generation_id)?;
    remove_old_reuse_epochs(repo).map_err(|error| {
        format!(
            "the current reuse cache was written, but an older epoch could not be removed: {error}"
        )
    })?;
    Ok(())
}

fn write_reuse_blob(
    dir: &std::path::Path,
    file_path: &str,
    file: &ReusedFileResolution,
) -> Result<(), String> {
    let json = serde_json::to_string(file)
        .map_err(|error| format!("{file_path}: could not encode the resolution: {error}"))?;
    // The cap is on the JSON, the size a reader will allocate, not the frame.
    if json.len() as u64 > REUSE_BLOB_MAX_BYTES {
        return Err(format!(
            "{file_path}: encoded resolution is {} bytes, over the {} byte cap",
            json.len(),
            REUSE_BLOB_MAX_BYTES
        ));
    }
    let frame = devmap_store::compress_json_frame(&json)
        .map_err(|error| format!("{file_path}: could not compress the resolution: {error}"))?;
    write_atomic(&reuse_blob_path(dir, file_path), &frame)
        .map_err(|error| format!("{file_path}: {error}"))
}

/// Write `bytes` to `dest` by renaming a sibling temp file over it.
///
/// The destination is removed first. Windows `rename` cannot replace a file
/// that already exists; the remove-then-rename is the portability measure.
/// This host is macOS, so that Windows path is unexecuted here.
fn write_atomic(dest: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut tmp_name = dest.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = dest.with_file_name(tmp_name);
    std::fs::write(&tmp, bytes)?;
    match std::fs::remove_file(dest) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            let remove_tmp = std::fs::remove_file(&tmp).err();
            return Err(match remove_tmp {
                Some(tmp_error) => std::io::Error::new(
                    error.kind(),
                    format!("{error}; and the temp file could not be removed: {tmp_error}"),
                ),
                None => error,
            });
        }
    }
    if let Err(error) = std::fs::rename(&tmp, dest) {
        let remove_tmp = std::fs::remove_file(&tmp).err();
        return Err(match remove_tmp {
            Some(tmp_error) => std::io::Error::new(
                error.kind(),
                format!("{error}; and the temp file could not be removed: {tmp_error}"),
            ),
            None => error,
        });
    }
    Ok(())
}

fn prune_reuse_blobs(
    dir: &std::path::Path,
    extractions: &[devmap_extract::model::Extraction],
) -> std::io::Result<()> {
    let keep: std::collections::BTreeSet<String> = extractions
        .iter()
        .map(|extraction| reuse_blob_stem(&extraction.file_path))
        .collect();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(REUSE_BLOB_SUFFIX) else {
            continue;
        };
        if stem.len() == 64
            && stem.bytes().all(|byte| byte.is_ascii_hexdigit())
            && !keep.contains(stem)
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

fn remove_old_reuse_epochs(repo: &std::path::Path) -> std::io::Result<()> {
    let state = devmap_extract::paths::state_dir(repo);
    // Every other `resolution-reuse-*` directory goes: another epoch's, and
    // another encoding's (the plain-JSON `resolution-reuse-<epoch>` included).
    let current = resolution_reuse_dir_name();
    let entries = match std::fs::read_dir(&state) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name.starts_with("resolution-reuse-") && name != current && entry.path().is_dir() {
            std::fs::remove_dir_all(entry.path())?;
        }
    }
    Ok(())
}

fn split_csv(raw: &Option<String>) -> Vec<String> {
    raw.as_ref()
        .map(|s| {
            s.split(',')
                .map(|p| p.trim().to_string())
                .filter(|p| !p.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Suggested source-file write set, or `None` for a full generation write.
///
/// Resolution reads two global maps — the symbol index and the type/method
/// index — and both are keyed by symbol *name*. A source file's edges can
/// change if its own content changed, or if a name it mentions was defined or
/// removed elsewhere. The closure is the changed files plus every file
/// mentioning such a name.
///
/// A resolution input is the exception. `tsconfig` `paths`, a `go.mod`
/// replace, and the other manifests [`devmap_extract::is_resolution_input_name`]
/// names change where importers bind without changing a symbol name and
/// without changing the importer's bytes. Reusing those files would keep the
/// old edge. Any such change is a full write.
///
/// Analysis always receives every edge. This set narrows the store write and
/// which files are resolved again. A file outside it is reused when its
/// content hash matches a cached pre-pass resolution. The store still checks
/// content and row digests before carrying a row forward.
///
/// Returns `None` (meaning "write everything") whenever the cheap, safe
/// answer is unavailable: no previous generation, a file added or deleted, or
/// a closure so large that narrowing it saves nothing. Falling back to a full
/// write is always correct; the danger is only ever narrowing too far.
fn affected_closure(
    store: &Store,
    extractions: &[devmap_extract::model::Extraction],
) -> anyhow::Result<Option<std::collections::BTreeSet<String>>> {
    use std::collections::{BTreeMap, BTreeSet};

    let previous_hashes = store.latest_file_hashes()?;
    if previous_hashes.is_empty() {
        return Ok(None); // No prior generation: this is a cold build.
    }
    // Nothing stored may be reused when the kernel that stored it is not the
    // kernel running now. Content hashes are unchanged across an extractor
    // upgrade — that is exactly the case this catches — so asking them first
    // would report "nothing changed" over payloads that are entirely stale.
    if !store.latest_generation_payload_is_current()? {
        return Ok(None);
    }
    // An added or removed file changes the file set itself; take the full path
    // rather than reason about it.
    if previous_hashes.len() != extractions.len() {
        return Ok(None);
    }

    let mut changed: BTreeSet<String> = BTreeSet::new();
    for extraction in extractions {
        match previous_hashes.get(&extraction.file_path) {
            Some(hash) if *hash == extraction.content_hash => {}
            Some(_) => {
                changed.insert(extraction.file_path.clone());
            }
            // A path present now but not before is an addition.
            None => return Ok(None),
        }
    }
    // A file the previous generation refused for the parse budget has an
    // unchanged hash and a payload describing nothing. Left out of `changed`,
    // the writer would carry that refused row forward and discard the
    // extraction this build just made of it, so the refusal could never heal.
    for path in store.latest_budget_refused_paths()? {
        if previous_hashes.contains_key(&path) {
            changed.insert(path);
        }
    }
    if changed.is_empty() {
        return Ok(Some(BTreeSet::new()));
    }
    // Manifest bytes are inputs to other files' resolution. The name closure
    // below cannot see that, and a narrowed write would carry the old edges
    // forward. Full write, full resolve.
    if changed.iter().any(|path| {
        devmap_extract::is_resolution_input_name(path.rsplit(['/', '\\']).next().unwrap_or(path))
    }) {
        return Ok(None);
    }

    let mut affected = changed.clone();
    let by_path: BTreeMap<&str, &devmap_extract::model::Extraction> = extractions
        .iter()
        .map(|ext| (ext.file_path.as_str(), ext))
        .collect();

    let mut changed_names: BTreeSet<String> = BTreeSet::new();
    let mut reverse_queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    let mut expanded_reverse: BTreeSet<String> = BTreeSet::new();
    let mut extra_target_files: Vec<String> = Vec::new();
    let mut extra_target_symbols: Vec<String> = Vec::new();
    let mut invalidated_dirs: BTreeSet<String> = BTreeSet::new();
    let mut invalidated_jvm_pkgs: BTreeSet<String> = BTreeSet::new();
    let mut invalidated_pkg_scopes: BTreeSet<String> = BTreeSet::new();
    let mut invalidated_cpp_ns: BTreeSet<String> = BTreeSet::new();
    let mut invalidated_csharp_ns: BTreeSet<String> = BTreeSet::new();
    let mut mod_targets: Vec<String> = Vec::new();

    for file in &changed {
        let Some(curr_ext) = by_path.get(file.as_str()).copied() else {
            return Ok(None);
        };
        let Some(prev_ext) = store.latest_extraction_for_path(file)? else {
            return Ok(None);
        };

        // Adding, removing, or retargeting a `mod foo;` / `#[path = "..."] mod foo;`
        // changes the crate membership and `pub(super)`/`pub(crate)` visibility of
        // the target module without changing any symbol names in the declaring file.
        if file.ends_with(".rs") {
            let current_mods = rust_mod_decls_of(curr_ext);
            let previous_mods = rust_mod_decls_of(&prev_ext);
            if current_mods != previous_mods {
                for (mod_name, spec) in current_mods
                    .symmetric_difference(&previous_mods)
                    .chain(current_mods.iter())
                {
                    for candidate in rust_mod_target_candidates(file, mod_name, spec) {
                        if by_path.contains_key(candidate.as_str()) {
                            mod_targets.push(candidate);
                        }
                    }
                }
            }
        }

        let before_surface =
            devmap_extract::semantic_surface::SemanticSurface::from_extraction(&prev_ext);
        let after_surface =
            devmap_extract::semantic_surface::SemanticSurface::from_extraction(curr_ext);

        // Global semantic facets (Rust `Deref` targets, blanket `impl` type
        // parameters, Swift `typealias` names) cannot be bounded locally; fall
        // back to full resolution without re-parsing unchanged files.
        if before_surface.global_facet_differs(&after_surface) {
            return Ok(None);
        }

        if before_surface == after_surface {
            continue;
        }

        changed_names.extend(before_surface.changed_bare_names(&after_surface));
        if expanded_reverse.insert(file.clone()) {
            reverse_queue.push_back(file.clone());
        }
        for sym in &prev_ext.symbols {
            extra_target_symbols.push(sym.qualified_name.clone());
        }
        for sym in &curr_ext.symbols {
            extra_target_symbols.push(sym.qualified_name.clone());
        }
        if let Some(pkg_node) =
            devmap_extract::semantic_surface::go_package_node(file, prev_ext.go_package.as_deref())
        {
            extra_target_files.push(pkg_node.clone());
            extra_target_symbols.push(pkg_node);
        }
        if let Some(pkg_node) =
            devmap_extract::semantic_surface::go_package_node(file, curr_ext.go_package.as_deref())
        {
            extra_target_files.push(pkg_node.clone());
            extra_target_symbols.push(pkg_node);
        }

        if before_surface.package_scope_changed(&after_surface, &curr_ext.language) {
            invalidated_dirs.insert(devmap_extract::semantic_surface::normalized_parent_dir(
                file,
            ));
            for pkg in prev_ext
                .jvm_package
                .iter()
                .chain(curr_ext.jvm_package.iter())
            {
                invalidated_jvm_pkgs.insert(pkg.clone());
            }
            for scope in before_surface
                .package_scopes
                .union(&after_surface.package_scopes)
            {
                invalidated_pkg_scopes.insert(scope.clone());
            }
            for ns in before_surface
                .cpp_namespace_scopes
                .union(&after_surface.cpp_namespace_scopes)
            {
                invalidated_cpp_ns.insert(ns.clone());
            }
            for ns in before_surface
                .csharp_namespace_scopes
                .union(&after_surface.csharp_namespace_scopes)
            {
                invalidated_csharp_ns.insert(ns.clone());
            }
        }
    }

    for target in mod_targets {
        if affected.insert(target.clone()) {
            if let Some(ext) = by_path.get(target.as_str()) {
                changed_names.extend(ext.symbols.iter().map(|s| s.name.clone()));
            }
            if expanded_reverse.insert(target.clone()) {
                reverse_queue.push_back(target);
            }
        }
    }

    if !invalidated_dirs.is_empty()
        || !invalidated_jvm_pkgs.is_empty()
        || !invalidated_pkg_scopes.is_empty()
        || !invalidated_cpp_ns.is_empty()
        || !invalidated_csharp_ns.is_empty()
    {
        for ext in extractions {
            let same_dir = invalidated_dirs.contains(
                &devmap_extract::semantic_surface::normalized_parent_dir(&ext.file_path),
            );
            let same_jvm = ext
                .jvm_package
                .as_ref()
                .is_some_and(|p| invalidated_jvm_pkgs.contains(p));
            let same_pkg_scope = ext
                .package_scopes
                .iter()
                .any(|s| invalidated_pkg_scopes.contains(&s.name));
            let same_cpp_ns = ext
                .cpp_namespace_scopes
                .iter()
                .any(|s| invalidated_cpp_ns.contains(&s.path.join("::")));
            let same_csharp_ns = ext
                .csharp_namespace_scopes
                .iter()
                .any(|s| invalidated_csharp_ns.contains(&s.path));
            if same_dir || same_jvm || same_pkg_scope || same_cpp_ns || same_csharp_ns {
                affected.insert(ext.file_path.clone());
                if expanded_reverse.insert(ext.file_path.clone()) {
                    reverse_queue.push_back(ext.file_path.clone());
                    if let Some(pkg_node) = devmap_extract::semantic_surface::go_package_node(
                        &ext.file_path,
                        ext.go_package.as_deref(),
                    ) {
                        extra_target_files.push(pkg_node.clone());
                        extra_target_symbols.push(pkg_node);
                    }
                }
            }
        }
    }

    let drain_reverse_bfs = |reverse_queue: &mut std::collections::VecDeque<String>,
                             extra_target_files: &mut Vec<String>,
                             extra_target_symbols: &mut Vec<String>,
                             affected: &mut BTreeSet<String>,
                             expanded_reverse: &mut BTreeSet<String>|
     -> anyhow::Result<bool> {
        while !reverse_queue.is_empty()
            || !extra_target_files.is_empty()
            || !extra_target_symbols.is_empty()
        {
            if affected.len() * 2 >= extractions.len() {
                return Ok(true);
            }
            let mut batch_files = std::mem::take(extra_target_files);
            let mut batch_symbols = std::mem::take(extra_target_symbols);
            while let Some(path) = reverse_queue.pop_front() {
                batch_files.push(path.clone());
                if let Some(ext) = by_path.get(path.as_str()) {
                    for sym in &ext.symbols {
                        batch_symbols.push(sym.qualified_name.clone());
                    }
                    if let Some(pkg_node) = devmap_extract::semantic_surface::go_package_node(
                        &ext.file_path,
                        ext.go_package.as_deref(),
                    ) {
                        batch_files.push(pkg_node.clone());
                        batch_symbols.push(pkg_node);
                    }
                }
            }
            let dependents = store.reverse_dependent_files(&batch_files, &batch_symbols)?;
            for dep in dependents {
                let Some(dep_ext) = by_path.get(dep.as_str()).copied() else {
                    continue;
                };
                affected.insert(dep.clone());
                if devmap_extract::semantic_surface::should_propagate_transitively(dep_ext)
                    && expanded_reverse.insert(dep.clone())
                {
                    reverse_queue.push_back(dep);
                }
            }
        }
        Ok(false)
    };

    if drain_reverse_bfs(
        &mut reverse_queue,
        &mut extra_target_files,
        &mut extra_target_symbols,
        &mut affected,
        &mut expanded_reverse,
    )? {
        return Ok(None);
    }

    if !changed_names.is_empty() {
        for extraction in extractions {
            if affected.contains(&extraction.file_path) {
                continue;
            }
            let mentions = extraction
                .calls
                .iter()
                .any(|call| changed_names.contains(&call.callee_name))
                || extraction
                    .references
                    .iter()
                    .any(|reference| changed_names.contains(&reference.name))
                || extraction.imports.iter().any(|import| {
                    import
                        .imported_names
                        .iter()
                        .any(|name| changed_names.contains(name))
                });
            if mentions {
                affected.insert(extraction.file_path.clone());
                if devmap_extract::semantic_surface::should_propagate_transitively(extraction)
                    && expanded_reverse.insert(extraction.file_path.clone())
                {
                    reverse_queue.push_back(extraction.file_path.clone());
                }
            }
        }
        if drain_reverse_bfs(
            &mut reverse_queue,
            &mut extra_target_files,
            &mut extra_target_symbols,
            &mut affected,
            &mut expanded_reverse,
        )? {
            return Ok(None);
        }
    }

    // Narrowing only pays when it actually narrows.
    if affected.len() * 2 >= extractions.len() {
        return Ok(None);
    }
    Ok(Some(affected))
}

fn rust_mod_decls_of(
    ext: &devmap_extract::model::Extraction,
) -> std::collections::BTreeSet<(String, String)> {
    ext.imports
        .iter()
        .filter_map(|imp| {
            let name = devmap_extract::model::rust_mod_declaration_name(&imp.raw_import)?;
            Some((name.to_string(), imp.module_specifier.clone()))
        })
        .collect()
}

fn rust_mod_target_candidates(declarer: &str, mod_name: &str, spec: &str) -> Vec<String> {
    let dir = declarer.rsplit_once('/').map_or("", |(d, _)| d);
    let file_name = declarer.rsplit('/').next().unwrap_or(declarer);
    let join = |base: &str, rel: &str| {
        let mut parts: Vec<&str> = base.split('/').filter(|s| !s.is_empty()).collect();
        for seg in rel.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                s => parts.push(s),
            }
        }
        parts.join("/")
    };
    let mut out = Vec::new();
    let tail = spec.strip_prefix("self::").unwrap_or(spec);
    if tail.contains('/') || tail.ends_with(".rs") || tail.starts_with('.') {
        out.push(join(dir, tail));
        return out;
    }
    let is_mod_root = matches!(file_name, "lib.rs" | "main.rs" | "mod.rs");
    let base = if is_mod_root {
        dir.to_string()
    } else {
        let stem = file_name.strip_suffix(".rs").unwrap_or(file_name);
        if dir.is_empty() {
            stem.to_string()
        } else {
            format!("{dir}/{stem}")
        }
    };
    out.push(join(&base, &format!("{mod_name}.rs")));
    out.push(join(&base, &format!("{mod_name}/mod.rs")));
    out
}

/// The summary rows for calls the resolver could not tie to a definition.
fn unresolved_summary(unattributed: usize, uninferred: usize, members: usize) -> Vec<String> {
    vec![
        format!(
            "  Unresolved: {unattributed} unattributed, {uninferred} uninferred receivers, {members} unresolved members (details: --verbose)"
        ),
        "    unattributed = a call to a bare name that no rule could bind although an indexed \
         symbol shares its name (may be a real resolver miss); uninferred receivers = method \
         calls whose receiver type was not inferred (a known limit, not a defect); unresolved \
         members = calls on a typed receiver whose type declares no member of that name"
            .to_string(),
    ]
}

/// Render the resolution rate under the human build summary.
///
/// Per language and sorted worst-first, because the corpus figure is not
/// actionable and the ordering is the whole point: a language sitting at zero
/// is a missing extractor, and it should be the first line a reader sees rather
/// than one they have to find. This is the readout that would have surfaced
/// W0.2's bug class — CFML and Terraform contributing no call edges while
/// reporting complete coverage — without anyone going looking for it.
fn print_resolution_rate(rate: &devmap_analyze::ResolutionRate) {
    for line in resolution_rate_lines(rate) {
        outln!("{line}");
    }
}

/// The lines [`print_resolution_rate`] prints, separated so a test can read them.
fn resolution_rate_lines(rate: &devmap_analyze::ResolutionRate) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(net) = rate.net_permille else {
        // No measured site was attempted. Saying "0.0%" here would report a
        // failure that never happened; the `Option` exists precisely to keep
        // the two apart. Sites may still exist (call-blind or vendored), and
        // "no attribution sites" would then be false.
        lines.push(if rate.resolved_sites + rate.unresolved_sites == 0 {
            "  Resolution rate: not measured (no attribution sites)".to_string()
        } else {
            format!(
                "  Resolution rate: not measured ({} resolved / {} unresolved site(s), \
                 none in a language with a call extractor outside vendored code)",
                rate.resolved_sites, rate.unresolved_sites
            )
        });
        push_excluded_sites(&mut lines, rate);
        push_language_rows(&mut lines, rate);
        return lines;
    };
    lines.push(format!(
        "  Resolution rate: {}.{}% net, {}.{}% gross ({} resolved / {} unresolved, {} explained \
         measured; {} sites total, {} excluded as vendored, {} as call-blind)",
        net / 10,
        net % 10,
        rate.gross_permille.map(|g| g / 10).unwrap_or(0),
        rate.gross_permille.map(|g| g % 10).unwrap_or(0),
        rate.measured_resolved_sites,
        rate.measured_unresolved_sites,
        rate.measured_explained_sites,
        rate.resolved_sites + rate.unresolved_sites,
        rate.vendored_sites,
        rate.call_blind_sites,
    ));
    push_excluded_sites(&mut lines, rate);
    push_language_rows(&mut lines, rate);
    lines
}

/// The worst-first per-language rows under the headline.
fn push_language_rows(lines: &mut Vec<String>, rate: &devmap_analyze::ResolutionRate) {
    let mut rows: Vec<(&String, &devmap_analyze::LanguageResolution)> =
        rate.by_language.iter().collect();
    // Worst first; a language that attempted nothing sorts last rather than
    // first, because `None` is "not measured" and not "measured at zero".
    rows.sort_by_key(|(language, row)| (row.net_permille.unwrap_or(u32::MAX), (*language).clone()));
    for (language, row) in rows.iter().take(RESOLUTION_RATE_LANGUAGES_SHOWN) {
        // Whether this row's own line already said "no call extractor", which
        // is the only thing that licenses leaving "calls" out of the list below.
        let said_no_call_extractor = row.net_permille.is_none() && !row.extracts_calls;
        lines.push(match row.net_permille {
            Some(net) => format!(
                "    {language:<12} {}.{}%  ({} resolved / {} unresolved)",
                net / 10,
                net % 10,
                row.resolved_sites,
                row.unresolved_sites
            ),
            None if !row.extracts_calls => format!(
                "    {language:<12} no call extractor in this build: not measured \
                 ({} non-call site(s) resolved, {} unresolved)",
                row.resolved_sites, row.unresolved_sites
            ),
            None => format!("    {language:<12} not measured (no attribution sites)"),
        });
        // Printed beside a *measured* row too, and that is the point: a language
        // can attribute calls perfectly and still have no heritage extractor, so
        // "no Extends edges in this corpus" reads as a fact about the code when
        // it is a fact about the build. `extracts_calls` already made this
        // sentence for one bit; the other three had no reader at all.
        let blind: Vec<&str> = row
            .blind_to
            .iter()
            .map(String::as_str)
            .filter(|name| !(said_no_call_extractor && *name == "calls"))
            .collect();
        if !blind.is_empty() {
            lines.push(format!(
                "    {:<12} …and this build extracts no {} for it, so an empty \
                 answer there is a hole and not a finding",
                "",
                blind.join("/")
            ));
        }
    }
    if rows.len() > RESOLUTION_RATE_LANGUAGES_SHOWN {
        lines.push(format!(
            "    … {} more language(s); the full breakdown is in `--json`",
            rows.len() - RESOLUTION_RATE_LANGUAGES_SHOWN
        ));
    }
}

/// Name what the headline figure leaves out, so a reader can tell a rate over
/// this repository's measured code from one over everything the walk saw.
fn push_excluded_sites(lines: &mut Vec<String>, rate: &devmap_analyze::ResolutionRate) {
    if rate.vendored_files > 0 || rate.vendored_sites > 0 {
        lines.push(format!(
            "    excluded as vendored: {} file(s), {} site(s); not this repository's code",
            rate.vendored_files, rate.vendored_sites
        ));
    }
    if rate.call_blind_sites > 0 {
        lines.push(format!(
            "    excluded as call-blind: {} site(s) in languages with no call extractor",
            rate.call_blind_sites
        ));
    }
}

/// How many languages the human readout names before deferring to `--json`.
///
/// Capped because a 35-language corpus would otherwise bury the build summary,
/// and the truncation is *stated* rather than silent — a capped list presented
/// as a whole one is the same error this work order exists to correct, one
/// level down.
const RESOLUTION_RATE_LANGUAGES_SHOWN: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;
    use devmap_analyze::{LanguageResolution, ResolutionRate};

    /// A writer that committed after this build's own generation leaves the
    /// blobs describing a generation that is no longer the store's latest. The
    /// binding must then be removed, not written: a missing binding refuses reuse.
    #[test]
    fn a_binding_is_withdrawn_when_the_build_is_no_longer_the_latest_generation() {
        let dir = std::env::temp_dir().join(format!("devmap-bind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("devmap.sqlite")).unwrap();
        let binding = reuse_binding_path(&dir);
        std::fs::write(&binding, b"{\"generation_id\":7,\"store\":\"x\"}").unwrap();
        // The store holds no generation 7 (or any), so 7 is not its latest.
        let why = bind_reuse_cache(&dir, &store, 7).unwrap_err();
        assert!(why.contains("no generation"), "the reason is named: {why}");
        assert!(!binding.exists(), "a stale binding must not survive");
        assert!(check_reuse_binding(&dir, &store).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The build summary says what its three unresolved counts mean, in plain
    /// words, and still carries every number and the `--verbose` pointer.
    #[test]
    fn the_unresolved_summary_explains_its_terms() {
        let rows = unresolved_summary(1534, 10561, 7).join("\n");
        for number in ["1534", "10561", "7"] {
            assert!(rows.contains(number), "{rows}");
        }
        assert!(rows.contains("--verbose"), "{rows}");
        assert!(
            rows.contains("bare name") && rows.contains("shares its name"),
            "unattributed is not explained: {rows}"
        );
        assert!(
            rows.contains("receiver")
                && rows.contains("not inferred")
                && rows.contains("declares no member"),
            "uninferred receivers is not explained: {rows}"
        );
    }

    #[test]
    fn a_manifest_path_is_a_resolution_input_and_a_source_path_is_not() {
        assert!(devmap_extract::is_resolution_input_name(
            "tsconfig.base.json"
        ));
        assert!(devmap_extract::is_resolution_input_name("go.mod"));
        assert!(!devmap_extract::is_resolution_input_name("main.ts"));
        assert!(!devmap_extract::is_resolution_input_name("main.py"));
        for path in [
            "tsconfig.base.json",
            "packages/app/tsconfig.json",
            "web/tsconfig.app.json",
            "go.mod",
            "cmd/go.mod",
        ] {
            let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
            assert!(
                devmap_extract::is_resolution_input_name(name),
                "{path} must force a full resolve"
            );
        }
        for path in ["packages/app/src/main.ts", "src/main.py", "lib.rs"] {
            let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
            assert!(
                !devmap_extract::is_resolution_input_name(name),
                "{path} is a source edit"
            );
        }
    }

    fn rate_with(rows: Vec<(&str, LanguageResolution)>) -> ResolutionRate {
        ResolutionRate {
            by_language: rows.into_iter().map(|(k, v)| (k.to_string(), v)).collect(),
            ..ResolutionRate::default()
        }
    }

    /// The JSON row says "stderr tail incomplete" as the readout does, and
    /// says nothing (`null`) for an outcome that has no tail to be incomplete.
    #[test]
    fn the_lsp_row_carries_whether_the_stderr_tail_is_incomplete() {
        use devmap_resolve::lsp::{LspDidNotRun, LspServerStatus};
        let row = |did_not_run: LspDidNotRun| {
            lsp_server_json(&LspServerStatus {
                binary: "dying-lsp".into(),
                did_not_run: Some(did_not_run),
                ..LspServerStatus::default()
            })
        };
        let cut_short = row(LspDidNotRun::NonZeroExit {
            code: Some(101),
            stderr: Some("half a thought".into()),
            stderr_complete: false,
            stderr_not_shown: 15904,
        });
        assert_eq!(cut_short["stderr_tail"], "half a thought");
        assert_eq!(cut_short["stderr_tail_incomplete"], true);
        assert_eq!(cut_short["stderr_bytes_not_shown"], 15904);
        let whole = row(LspDidNotRun::NonZeroExit {
            code: Some(101),
            stderr: Some("whole".into()),
            stderr_complete: true,
            stderr_not_shown: 0,
        });
        assert_eq!(whole["stderr_tail_incomplete"], false);
        assert_eq!(whole["stderr_bytes_not_shown"], 0);
        let timed_out = row(LspDidNotRun::TimedOut);
        assert!(timed_out["stderr_tail_incomplete"].is_null());
        assert!(timed_out["stderr_bytes_not_shown"].is_null());
    }

    /// A call-blind row prints no percent, never claims "0 attribution sites"
    /// while sites resolved, and keeps "calls" out of the "extracts no" list
    /// only because its own line already said so.
    #[test]
    fn a_call_blind_row_is_not_scored_and_does_not_claim_zero_sites() {
        let mut rate = rate_with(vec![(
            "html",
            LanguageResolution {
                extracts_calls: false,
                blind_to: vec!["calls".into(), "imports".into(), "heritage".into()],
                resolved_sites: 126,
                ..LanguageResolution::default()
            },
        )]);
        rate.resolved_sites = 126;
        rate.net_permille = Some(500);
        let text = resolution_rate_lines(&rate).join("\n");
        assert!(!text.contains("100.0%"), "{text}");
        assert!(!text.contains("0 attribution sites"), "{text}");
        assert!(
            text.contains("no call extractor in this build: not measured (126 non-call"),
            "{text}"
        );
        assert!(text.contains("extracts no imports/heritage"), "{text}");
    }

    /// A row that did not say "no call extractor" keeps "calls" in the list.
    #[test]
    fn calls_stay_in_the_blind_list_unless_the_line_said_it() {
        let rate = rate_with(vec![(
            "odd",
            LanguageResolution {
                extracts_calls: true,
                net_permille: None,
                blind_to: vec!["calls".into()],
                ..LanguageResolution::default()
            },
        )]);
        let text = resolution_rate_lines(&rate).join("\n");
        assert!(text.contains("extracts no calls"), "{text}");
    }

    /// The headline names what it leaves out, and a headline with sites but no
    /// measured language does not say there were none.
    #[test]
    fn excluded_vendored_and_call_blind_sites_are_named() {
        let mut rate = rate_with(vec![]);
        rate.resolved_sites = 3;
        rate.unresolved_sites = 2;
        rate.vendored_files = 13;
        rate.vendored_sites = 5;
        let text = resolution_rate_lines(&rate).join("\n");
        assert!(!text.contains("no attribution sites"), "{text}");
        assert!(text.contains("13 file(s), 5 site(s)"), "{text}");
    }

    fn counts(
        refused: usize,
        retried: usize,
        not_retried: usize,
        still: usize,
    ) -> devmap_extract::progress::BudgetRetryCounts {
        devmap_extract::progress::BudgetRetryCounts {
            refused,
            retried,
            recovered: retried.saturating_sub(still),
            not_retried,
            still_refused: still,
        }
    }

    /// A build that left files refused says so with their number, and a
    /// healthy build says nothing.
    #[test]
    fn a_refused_file_is_said_out_loud_and_a_clean_build_is_silent() {
        assert_eq!(parse_budget_diagnostic(&counts(0, 0, 0, 0)), None);
        assert_eq!(
            parse_budget_diagnostic(&counts(5, 5, 0, 0)),
            None,
            "recovered is not refused"
        );
        let line =
            parse_budget_diagnostic(&counts(30, 17, 13, 14)).expect("14 files stayed refused");
        assert!(
            line.starts_with(
                "parse budget: 14 file(s) refused after 17 serial retries (13 not retried)"
            ),
            "{line}"
        );
        assert!(line.contains("devmap status"), "{line}");
    }

    /// The diagnostic states what the counts show and does not claim a cause
    /// it cannot know. `BudgetRetryCounts` records no CPU starvation and no
    /// priority, so a refusal that survived its retry (a pathological file on
    /// a normal-priority host included) must not tell the reader to rebuild at
    /// normal priority, whether or not the retry phase ran out of time.
    #[test]
    fn the_diagnostic_does_not_claim_a_priority_cause_the_build_never_observed() {
        // Retried to the end, refused again: no deadline involved.
        let retried_all =
            parse_budget_diagnostic(&counts(3, 3, 0, 3)).expect("3 files stayed refused");
        // The retry phase stopped early.
        let stopped =
            parse_budget_diagnostic(&counts(30, 17, 13, 14)).expect("14 files stayed refused");
        for line in [&retried_all, &stopped] {
            assert!(!line.to_lowercase().contains("priority"), "{line}");
            assert!(!line.to_lowercase().contains("rebuild"), "{line}");
        }
        assert!(
            !retried_all.contains("deadline"),
            "no file was left unretried, so no deadline is evidenced: {retried_all}"
        );
        assert!(
            stopped.contains("13 of them") && stopped.contains("deadline"),
            "files left unretried are named with the phase stopping early: {stopped}"
        );
    }

    /// The JSON key carries the same five counts, under the names the
    /// snapshot uses, so the two cannot disagree.
    #[test]
    fn the_parse_budget_key_is_the_snapshot_counts() {
        let json = parse_budget_json(&counts(30, 17, 13, 14));
        assert_eq!(
            json,
            serde_json::json!({"refused": 30, "retried": 17, "recovered": 3, "not_retried": 13, "still_refused": 14})
        );
    }

    /// CSV path lists drop blanks and keep every real entry.
    ///
    /// `split_csv` feeds `--affected` and `--deleted`, which decide what a
    /// differential build rewrites. Returning an empty vec makes every build
    /// look like nothing changed; inverting the emptiness filter keeps only
    /// the blanks.
    #[test]
    fn csv_paths_are_trimmed_and_blanks_dropped() {
        assert_eq!(split_csv(&None), Vec::<String>::new());
        assert_eq!(split_csv(&Some(String::new())), Vec::<String>::new());
        assert_eq!(
            split_csv(&Some("a.py, b.py ,, c.py".to_string())),
            vec!["a.py".to_string(), "b.py".to_string(), "c.py".to_string()],
            "entries are trimmed, blanks dropped, and every real path kept"
        );
        assert_eq!(
            split_csv(&Some("only.py".to_string())),
            vec!["only.py".to_string()],
            "a single entry with no comma must survive"
        );
    }

    #[test]
    fn reuse_falls_back_when_the_subset_cannot_stand_in_for_a_cold_resolve() {
        use std::sync::Arc;

        use devmap_resolve::{
            LangFamily, Resolution, ResolutionResult, UnresolvedClass, UnresolvedKind,
            UnresolvedReference,
        };

        let limits = ResolutionLimits::default();
        let mut reused = std::collections::BTreeMap::new();
        reused.insert(
            "kept.py".to_string(),
            ReusedFileResolution {
                content_hash: 1,
                edges: Vec::new(),
                unresolved: Vec::new(),
                package_groups: std::collections::BTreeMap::new(),
            },
        );
        let outcome = |visits| ResolveReuse {
            result: ResolutionResult {
                edges: Vec::new(),
                receiver_types: std::collections::BTreeMap::new(),
                reexport_chains: std::collections::BTreeMap::new(),
                unresolved: Vec::new(),
            },
            produced: std::collections::BTreeMap::new(),
            budget: ResolutionBudgetUsage {
                visits,
                retained_bytes: 0,
                evidence_bytes: 0,
            },
        };
        assert!(
            !reuse_must_fall_back(
                &std::collections::BTreeMap::new(),
                None,
                &outcome(1),
                &limits
            ),
            "an empty reuse map is a full resolve"
        );
        assert!(
            reuse_must_fall_back(&reused, None, &outcome(0), &limits),
            "reuse without the last full resolve's charges is not comparable"
        );
        let saved = ResolutionBudgetUsage {
            visits: limits.candidate_visits - 10,
            retained_bytes: 0,
            evidence_bytes: 0,
        };
        assert!(
            reuse_must_fall_back(&reused, Some(&saved), &outcome(11), &limits),
            "the sum of the last full resolve and this edit exceeding the budget falls back"
        );
        assert!(
            !reuse_must_fall_back(&reused, Some(&saved), &outcome(10), &limits),
            "a sum that stays inside the budget keeps the reused files"
        );
        let mut gapped = outcome(0);
        gapped.result.unresolved.push(UnresolvedReference {
            source_file: "fresh.py".into(),
            source_symbol: "fresh.py".into(),
            callee_name: "name".into(),
            kind: UnresolvedKind::Call,
            resolution: Resolution::CappedGlobal {
                candidates: Arc::<[(String, String)]>::from(vec![]),
                total: Some(4),
                limit: Arc::<str>::from("candidate visits"),
                family: LangFamily::Python,
            },
            class: UnresolvedClass::Unresolved,
            receiver: None,
            site: None,
        });
        assert!(
            reuse_must_fall_back(&reused, Some(&saved), &gapped, &limits),
            "a budget gap while files were reused resolves every file again"
        );
    }

    #[test]
    fn affected_closure_invalidates_rust_mod_and_path_targets_without_symbol_changes() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-mod-closure-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let db = dir.join("devmap.sqlite");
        let store = Store::open(&db).unwrap();

        let ext_sub = devmap_extract::extract_file("src/sub.rs", "pub(super) fn f() {}\n");
        let ext_alt = devmap_extract::extract_file("src/alt.rs", "pub(super) fn f() {}\n");
        let ext_lib_v1 = devmap_extract::extract_file("src/lib.rs", "mod sub;\n");
        let mut exts_v1 = vec![ext_lib_v1, ext_sub.clone(), ext_alt.clone()];
        let mut exts_v2_rest = vec![ext_sub, ext_alt];
        for i in 0..6 {
            let filler = devmap_extract::extract_file(
                &format!("src/u{i}.rs"),
                &format!("pub fn unused_{i}() {{}}\n"),
            );
            exts_v1.push(filler.clone());
            exts_v2_rest.push(filler);
        }
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts_v1);
        let resolution = resolver.resolve_all(&exts_v1).unwrap();
        let analysis =
            devmap_analyze::analyze_with_discovery(&exts_v1, &resolution, Default::default());
        store
            .save_generation(&exts_v1, &resolution, &analysis)
            .unwrap();

        let ext_lib_v2 =
            devmap_extract::extract_file("src/lib.rs", "#[path = \"alt.rs\"] mod sub;\n");
        let mut exts_v2 = vec![ext_lib_v2];
        exts_v2.extend(exts_v2_rest);
        let affected = affected_closure(&store, &exts_v2)
            .unwrap()
            .expect("narrowed closure");
        let _ = std::fs::remove_dir_all(&dir);

        assert!(affected.contains("src/lib.rs"), "{affected:?}");
        assert!(
            affected.contains("src/sub.rs"),
            "previous mod target must be invalidated: {affected:?}"
        );
        assert!(
            affected.contains("src/alt.rs"),
            "new #[path] mod target must be invalidated: {affected:?}"
        );
    }

    #[test]
    fn affected_closure_keeps_body_only_edit_local_and_propagates_reexports_and_global_facets() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-surface-closure-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("devmap.sqlite");
        let store = Store::open(&db).unwrap();

        let ext_a_v1 = devmap_extract::extract_file(
            "src/a.ts",
            "export class SvcA { run() {} }\nexport class SvcB { run() {} }\nexport function make(): SvcA { return new SvcA(); }\n",
        );
        let ext_barrel1 =
            devmap_extract::extract_file("src/barrel1.ts", "export { make } from './a';\n");
        let ext_barrel2 =
            devmap_extract::extract_file("src/barrel2.ts", "export { make } from './barrel1';\n");
        let ext_consumer = devmap_extract::extract_file(
            "src/consumer.ts",
            "import { make } from './barrel2';\nexport function go() { const s = make(); s.run(); }\n",
        );
        let ext_deref_v1 = devmap_extract::extract_file(
            "src/deref.rs",
            "pub struct Inner;\npub struct Guard(Inner);\n",
        );
        let mut exts_v1 = vec![
            ext_a_v1.clone(),
            ext_barrel1.clone(),
            ext_barrel2.clone(),
            ext_consumer.clone(),
            ext_deref_v1.clone(),
        ];
        let mut fillers = Vec::new();
        for i in 0..12 {
            let filler = devmap_extract::extract_file(
                &format!("src/filler_{i}.ts"),
                &format!("export function filler_{i}() {{ return {i}; }}\n"),
            );
            exts_v1.push(filler.clone());
            fillers.push(filler);
        }

        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&exts_v1);
        let resolution = resolver.resolve_all(&exts_v1).unwrap();
        let analysis =
            devmap_analyze::analyze_with_discovery(&exts_v1, &resolution, Default::default());
        store
            .save_generation(&exts_v1, &resolution, &analysis)
            .unwrap();

        // 1. Body-only edit in src/a.ts keeps affected limited to src/a.ts.
        let ext_a_body = devmap_extract::extract_file(
            "src/a.ts",
            "export class SvcA { run() {} }\nexport class SvcB { run() {} }\nexport function make(): SvcA {\n  const x = 123;\n  return new SvcA();\n}\n",
        );
        let mut exts_body = vec![
            ext_a_body,
            ext_barrel1.clone(),
            ext_barrel2.clone(),
            ext_consumer.clone(),
            ext_deref_v1.clone(),
        ];
        exts_body.extend(fillers.clone());
        let body_affected = affected_closure(&store, &exts_body)
            .unwrap()
            .expect("body-only edit should narrow");
        assert_eq!(
            body_affected,
            std::collections::BTreeSet::from(["src/a.ts".to_string()]),
            "body-only edit must not invalidate dependents"
        );

        // 2. Return-type edit in src/a.ts propagates transitively through barrel1 -> barrel2 -> consumer.
        let ext_a_ret = devmap_extract::extract_file(
            "src/a.ts",
            "export class SvcA { run() {} }\nexport class SvcB { run() {} }\nexport function make(): SvcB { return new SvcB(); }\n",
        );
        let mut exts_ret = vec![
            ext_a_ret,
            ext_barrel1.clone(),
            ext_barrel2.clone(),
            ext_consumer.clone(),
            ext_deref_v1,
        ];
        exts_ret.extend(fillers.clone());
        let ret_affected = affected_closure(&store, &exts_ret)
            .unwrap()
            .expect("transitive re-export closure should still narrow below 50%");
        assert!(ret_affected.contains("src/a.ts"), "{ret_affected:?}");
        assert!(ret_affected.contains("src/barrel1.ts"), "{ret_affected:?}");
        assert!(ret_affected.contains("src/barrel2.ts"), "{ret_affected:?}");
        assert!(ret_affected.contains("src/consumer.ts"), "{ret_affected:?}");

        // 3. Global semantic facet edit (Rust Deref target) falls back to None (full resolution).
        let ext_deref_v2 = devmap_extract::extract_file(
            "src/deref.rs",
            "pub struct Inner;\npub struct Guard(Inner);\nimpl Deref for Guard { type Target = Inner; fn deref(&self) -> &Self::Target { &self.0 } }\n",
        );
        let mut exts_deref = vec![
            ext_a_v1,
            ext_barrel1,
            ext_barrel2,
            ext_consumer,
            ext_deref_v2,
        ];
        exts_deref.extend(fillers);
        let deref_affected = affected_closure(&store, &exts_deref).unwrap();
        assert!(
            deref_affected.is_none(),
            "Rust Deref target edit must fall back to full resolution: {deref_affected:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
