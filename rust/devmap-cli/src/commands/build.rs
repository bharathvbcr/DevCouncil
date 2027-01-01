use std::path::PathBuf;

use devmap_resolve::interned::{
    EdgeRef, InternedResolutionResult, InterningResolutionChunkSink, ResolutionView,
    UnresolvedClassRef, UnresolvedRef,
};
use devmap_resolve::resolver::{
    DeltaIndexOutcome, ResolutionChunkSink, DEFAULT_RESOLUTION_CHUNK_SIZE,
};
use devmap_resolve::{ResolutionLimits, Resolver};
use devmap_store::payload_stage::{PayloadStagingDb, PreparedStagedBatch, StagedBatchSender};
use devmap_store::reuse_cache::{
    apply_reused_lsp_blobs, changed_file_state, changed_file_state_from_hashes,
    check_delta_state_eligible, load_analysis_extractions_from_store,
    load_resolution_edges_for_paths_from_store, load_resolution_edges_from_store,
    load_resolution_meta_from_store, load_resolution_reuse, load_resolver_snapshot_from_store,
    persist_lsp_reuse_with_deps, persist_resolution_reuse_prewritten,
    previous_resolution_disabled_rung, read_prior_reuse_digests, remove_old_reuse_epochs,
    reuse_must_fall_back_streamed, unbind_reuse_cache, DiskResolutionChunkSink, LoadedReuse,
    Stage2SidecarWriter, StreamedReuseMetadata,
};
use devmap_store::{
    current_git_head, encode_resolver_snapshot_zst_to_temp_file, encode_seam_state_zst,
    serialize_delta_limits_json, serialize_delta_usage_json, DeltaGenerationPersist,
    DeltaResolverPatchPersist, GenerationSidecars, GenerationWriteOpts, Store, TempBlobFile,
    DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD, GENERATION_RETENTION,
};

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
    /// unresolved. Off unless passed. Configured servers on PATH
    /// (rust-analyzer, gopls, pyright, typescript-language-server, clangd,
    /// jdtls, kotlin-language-server, csharp-ls/omnisharp, ruby-lsp/solargraph,
    /// sourcekit-lsp) may add `LanguageServer` / `LanguageServerDispatch`
    /// edges; a missing or hung server is reported as did-not-run and never as
    /// zero edges from a run. Unresolved sites stay in the ledger unless a
    /// server actually names a target inside the repository — there is no
    /// bare-name fallback.
    #[arg(long)]
    pub(crate) lsp: bool,
    /// Wall-clock timeout in seconds for the `--lsp` pass (default: 90).
    #[arg(long, value_name = "SECS", requires = "lsp")]
    pub(crate) lsp_timeout: Option<u64>,
    /// Resident memory cap in MiB for each `--lsp` server process (default: 2048; 0 disables).
    #[arg(long, value_name = "MB", requires = "lsp")]
    pub(crate) lsp_memory_mb: Option<u64>,
    /// Maximum unresolved files opened per `--lsp` server (default: 256).
    #[arg(long, value_name = "N", requires = "lsp")]
    pub(crate) lsp_max_files: Option<usize>,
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

/// Unified resolved-graph handle held across Stages 3 and 4: standard cold and
/// delta builds hold the compact corpus-interned representation; `--lsp` keeps
/// the owned `ResolutionResult` mutated in place by language servers.
enum BuildResolution {
    Owned(devmap_resolve::ResolutionResult),
    Interned(InternedResolutionResult),
}

impl ResolutionView for BuildResolution {
    #[inline]
    fn edge_count(&self) -> usize {
        match self {
            Self::Owned(r) => r.edge_count(),
            Self::Interned(r) => r.edge_count(),
        }
    }

    #[inline]
    fn unresolved_count(&self) -> usize {
        match self {
            Self::Owned(r) => r.unresolved_count(),
            Self::Interned(r) => r.unresolved_count(),
        }
    }

    #[inline]
    fn edge_at(&self, index: usize) -> EdgeRef<'_> {
        match self {
            Self::Owned(r) => r.edge_at(index),
            Self::Interned(r) => r.edge_at(index),
        }
    }

    #[inline]
    fn unresolved_at(&self, index: usize) -> UnresolvedRef<'_> {
        match self {
            Self::Owned(r) => r.unresolved_at(index),
            Self::Interned(r) => r.unresolved_at(index),
        }
    }

    fn budget_gaps_view(&self) -> Vec<devmap_resolve::ResolutionBudgetGap> {
        match self {
            Self::Owned(r) => r.budget_gaps_view(),
            Self::Interned(r) => r.budget_gaps_view(),
        }
    }
}

const STAGE_EXTRACT_BATCH_FILES: usize = 256;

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
            lsp_timeout: None,
            lsp_memory_mb: None,
            lsp_max_files: None,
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
        max_json_bytes: devmap_wire_budget::DEFAULT_CLI_JSON_BYTES,
        progress: crate::cli::ProgressMode::Never,
        verbose: false,
        no_freshness_walk: false,
        no_daemon: true,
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
        lsp_timeout,
        lsp_memory_mb,
        lsp_max_files,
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
    let effective_lsp = *lsp;

    // Route eligible incremental (and daemon-hosted full) builds through a
    // live, schema-compatible `devmap serve` daemon so consecutive builds
    // reuse retained workspace extractions, resolver index, and incremental
    // graph analysis without cold reloads.
    let daemon_build_eligible = !*verify_rows
        && !*write_manifest
        && !*write_repo_map
        && output.is_none()
        && graph_output.is_none()
        && !*guides
        && !*adopt_guides
        && !*force
        && !effective_lsp
        && seed_from.is_none()
        && affected_flag.is_none()
        && deleted.is_none()
        && *resolve_limits == crate::cli::ResolveLimitFlags::default()
        // The daemon builds into the store it has open, and this one has to be
        // written anew.
        && (!*full || crate::commands::seed::is_built_here(&cli.db()));
    if daemon_build_eligible {
        match crate::daemon_client::try_build(cli, *full) {
            crate::daemon_client::DaemonQueryOutcome::Answered(result) => {
                let gen_id = result
                    .get("generation_id")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                progress.complete(gen_id);
                if !emit_output {
                    return Ok(());
                }
                if cli.json {
                    emit_json(cli, &result)?;
                } else {
                    let files = result
                        .get("files_indexed")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let symbols = result
                        .get("symbols")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let edges = result
                        .get("edges")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let dead = result
                        .get("dead_candidates")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    let _ = std::io::Write::write_fmt(
                        &mut std::io::stdout(),
                        format_args!(
                            "Built generation #{gen_id} (warm daemon): {files} files, {symbols} symbols, {edges} edges, {dead} dead candidates\n"
                        ),
                    );
                }
                return Ok(());
            }
            crate::daemon_client::DaemonQueryOutcome::Rejected(err) => return Err(err),
            crate::daemon_client::DaemonQueryOutcome::Fallback => {}
        }
    }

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
    let mut staged_seed = match &seed {
        Some(seed) => seed.stage(cli, progress)?,
        None => None,
    };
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
    if let Some(damage) = progress.timed("store:fts_check", || {
        if *full {
            store.search_index_damage_deep()
        } else {
            // Not the fast probe, which reads one index page and one symbol:
            // the watermark already spares an index nothing has touched since
            // it was last checked.
            store.search_index_damage()
        }
    })? {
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
    let mut fresh_store = None;
    let store = if *full
        && staged_seed.is_none()
        && store.index_origin()?.kind != devmap_store::index_origin::OriginKind::Built
    {
        progress.note(format_args!(
            "the index at {} is not recorded as built from this checkout's files, so it is \
             replaced by a new store: generations count from 1 again and `devmap history` \
             starts over",
            cli.db().display()
        ));
        let fresh = crate::commands::seed::FreshStore::beside(cli.db(), store)?;
        let store = Store::open(fresh.staged_path())?;
        store.bind_repo_root(path)?;
        fresh_store = Some(fresh);
        store
    } else {
        store
    };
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
    // The unchanged check below needs only `(path, content_hash)` plus project
    // manifests, so streaming file hashes and collecting manifests in one
    // directory walk keeps unchanged builds in O(files) memory without
    // buffering the corpus or walking the tree a second time. Source bytes are
    // read only when files actually change (or `--full` / `--lsp` is passed).
    progress.display.detail("discovering source files");
    let scan_progress = std::sync::Arc::new(devmap_extract::progress::FileProgress::default());
    progress
        .display
        .files("reading", std::sync::Arc::clone(&scan_progress));
    // A file that still has the identity it was last hashed under is not read
    // again. `--full` takes nothing on trust and reads every one.
    let known_hashes = match store.latest_generation_id()? {
        Some(generation) if !*full => store.known_source_hashes(generation, path),
        _ => None,
    };
    let scanned_combined = progress.timed("scan:read", || {
        devmap_extract::scan_tree_hashes_and_manifests_with(
            path,
            devmap_extract::HashScanOptions {
                progress: Some(&scan_progress),
                known: known_hashes.as_ref(),
                ..Default::default()
            },
        )
    })?;
    let devmap_extract::ScannedTreeHashesAndManifests {
        hashes: scanned_hashes,
        manifests,
    } = scanned_combined;
    let source_identities =
        store.source_identities_record(path, &scanned_hashes, known_hashes.as_ref());
    drop(known_hashes);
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
        scanned_hashes.report.refusals().collect();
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
    let over_limit: Vec<(&String, u64, u64)> = scanned_hashes.report.over_limit().collect();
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
    let package_manifests = devmap_extract::PackageManifestSet::from_project_manifests(&manifests);
    // Kept past `manifests` for the one caller that reassembles a whole
    // resolution from per-file state and has to put the contract nodes back.
    let contract_artifacts = manifests.contracts.clone();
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
    let discovery_inventory =
        devmap_store::DiscoveryInventory::of(&scanned_hashes.report, &manifests);
    let excluded_by_policy = devmap_store::excluded_by_policy_inventory(&scanned_hashes.report);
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
    // against extractions. `ScannedTreeHashes::file_delta` compares
    // the same `(path, content_hash)` pairs the extractions carry —
    // every `Extraction` is built with `source_identity(source)` over the
    // bytes discovery read, and a cached payload is only ever served
    // for a key built from those same bytes and a matching `file_path`
    // — so the verdict is the one extraction would have produced, for
    // the cost of an FNV pass instead of 1,311 store round-trips.
    let previous = progress.timed("scan:previous_hashes", || store.latest_file_hashes())?;
    let file_delta = scanned_hashes.file_delta(&previous);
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
        && !effective_lsp
        && generation_root_matches
        && !previous.is_empty()
        && previous.len() == scanned_hashes.hashes.len()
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
            && store.latest_policy_rule_set()?.as_deref() == Some(policy_rule_set.as_str())
            && store.latest_package_manifests()?.fingerprint == package_manifests.fingerprint;
        if unchanged {
            let file_count = scanned_hashes.hashes.len();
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
            let vacuum = progress.timed("persist:vacuum", || vacuum(&store, path, progress))?;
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
            if let Some(record) = source_identities.filter(|record| record.adds_evidence()) {
                write_source_identities(progress, record, generation);
            }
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

    let limits: ResolutionLimits = (*resolve_limits).into();
    let env_disabled_rung = std::env::var_os("DEVMAP_DISABLE_RUNG").is_some_and(|v| !v.is_empty());

    // Attempt the delta fast path: selective extraction + persisted Resolver
    // index + file-scoped delta invalidation + incremental resolution merge.
    // Any incompatibility (manifest drift, global-surface mutation, added/
    // deleted file, missing/corrupt sidecar, budget limit, `--full`, `--lsp`,
    // `DEVMAP_DISABLE_RUNG`) falls back cleanly to the full path below.
    struct DeltaFastPathOutput {
        extractions: Vec<devmap_extract::Extraction>,
        prev_extractions: Vec<devmap_extract::Extraction>,
        extraction_snapshot: devmap_extract::progress::FileSnapshot,
        resolution: devmap_resolve::ResolutionResult,
        prev_resolution: devmap_resolve::ResolutionResult,
        files_resolved: usize,
        usage: devmap_resolve::resolver::ResolutionBudgetUsage,
        change_state: devmap_store::reuse_cache::ChangedFileState,
        resolver_degraded_reason: Option<String>,
        narrowed_paths: Vec<String>,
        delta_persist: Option<DeltaGenerationPersist>,
        resolver_snapshot_file: Option<std::sync::Arc<TempBlobFile>>,
        resolver_snapshot_rewritten: bool,
    }

    // Where the build stages and streams: beside the store it will write.
    let staging_dir = active_db
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut delta_output: Option<DeltaFastPathOutput> = None;

    if !*full
        && !effective_lsp
        && !env_disabled_rung
        && check_delta_state_eligible(&store, &limits).is_ok()
    {
        let (scanned_change, current_hashes, previous_changed_hashes, deleted_paths) = progress
            .timed("affected:changes", || {
                changed_file_state_from_hashes(&store, &scanned_hashes)
            })?;
        if scanned_change.can_reuse
            && scanned_change.can_narrow_write
            && deleted_paths.is_empty()
            && !scanned_change.changed.is_empty()
        {
            match load_resolver_snapshot_from_store(&store, &manifests) {
                Ok(mut delta_resolver) => {
                    progress.display.detail(&format!(
                        "extracting {} (delta)",
                        progress::count(scanned_change.changed.len(), "changed file")
                    ));
                    let delta_extract_progress =
                        std::sync::Arc::new(devmap_extract::progress::FileProgress::default());
                    progress
                        .display
                        .files("extracting", std::sync::Arc::clone(&delta_extract_progress));
                    let delta_interrupt = crate::interrupt::InterruptWatch::install();
                    let changed_paths_vec: Vec<String> =
                        scanned_change.changed.iter().cloned().collect();
                    let changed_sources = progress.timed("scan:read_changed", || {
                        devmap_extract::read_sources_for_paths(path, &changed_paths_vec)
                    })?;
                    let changed_extractions = progress.timed("extract:files", || {
                        devmap_store::extract_selective_from_sources(
                            &store,
                            &changed_sources,
                            Some(&delta_extract_progress),
                            Some(delta_interrupt.cancel().flag()),
                        )
                    })?;
                    drop(changed_sources);
                    if !delta_interrupt.settle() {
                        return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
                    }
                    let changed_paths: Vec<String> =
                        scanned_change.changed.iter().cloned().collect();
                    let prior_changed_extractions = devmap_store::load_cached_extractions_by_hash(
                        &store,
                        &changed_paths,
                        &previous_changed_hashes,
                    )?;
                    let delta_outcome = progress.timed("resolver:index", || {
                        // A `.go` file nobody indexes can come or go beside the
                        // indexed ones, and no extraction shows it.
                        let go_dirs_on_disk: std::collections::BTreeSet<String> =
                            devmap_extract::go_dirs_with_unindexed_files(
                                path,
                                current_hashes.keys().map(String::as_str),
                            )
                            .into_iter()
                            .collect();
                        Ok::<_, !>(match prior_changed_extractions.as_deref() {
                            _ if go_dirs_on_disk
                                != *delta_resolver.go_dirs_incomplete_on_disk() =>
                            {
                                DeltaIndexOutcome::FallbackRequired(
                                    "a Go package directory gained or lost a file that is not \
                                     indexed"
                                        .to_string(),
                                )
                            }
                            Some(prior_extractions) => delta_resolver.update_extractions_delta(
                                &changed_extractions,
                                prior_extractions,
                                &deleted_paths,
                            ),
                            None => DeltaIndexOutcome::FallbackRequired(
                                "prior cached extraction unavailable for changed file".to_string(),
                            ),
                        })
                    })?;
                    match delta_outcome {
                        DeltaIndexOutcome::Applied {
                            mutated_buckets,
                            resolver_mutated,
                            ..
                        } => {
                            match load_resolution_meta_from_store(
                                &store,
                                &mutated_buckets,
                                &scanned_change.changed,
                            ) {
                                Ok((mut res_meta, invalidated_paths)) => {
                                    match devmap_store::load_cached_extractions_by_hash(
                                        &store,
                                        &invalidated_paths,
                                        &current_hashes,
                                    )? {
                                        Some(invalidated_extractions) => {
                                            let target_count = changed_extractions.len()
                                                + invalidated_extractions.len();
                                            progress.stage(
                                                2,
                                                format_args!(
                                                    "resolving {} (delta)",
                                                    progress::count(target_count, "file")
                                                ),
                                            );
                                            match delta_resolver.compute_delta_resolution_patch(
                                                &changed_extractions,
                                                &invalidated_extractions,
                                                &deleted_paths,
                                                &mut res_meta,
                                                limits,
                                            ) {
                                                Ok(patch) => {
                                                    let delta_usage = patch.usage;
                                                    let resolver_degraded_reason =
                                                        delta_resolver.degraded_reason();
                                                    let mut narrowed_paths_set: std::collections::BTreeSet<String> =
                                                        scanned_change
                                                            .changed
                                                            .iter()
                                                            .cloned()
                                                            .collect();
                                                    narrowed_paths_set
                                                        .extend(invalidated_paths.iter().cloned());
                                                    let affected_file_deps: std::collections::BTreeMap<
                                                        String,
                                                        Vec<u64>,
                                                    > = narrowed_paths_set
                                                        .iter()
                                                        .filter_map(|p| {
                                                            res_meta
                                                                .file_index_deps
                                                                .get(p)
                                                                .map(|deps| (p.clone(), deps.clone()))
                                                        })
                                                        .collect();
                                                    let pending_patches = store
                                                        .delta_resolver_patch_count()
                                                        .unwrap_or(0);
                                                    let should_compact_resolver = pending_patches
                                                        .saturating_add(1)
                                                        >= DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD;
                                                    let (delta_persist, resolver_snapshot_file) =
                                                        if delta_resolver.can_snapshot() {
                                                            let snapshot_or_patch =
                                                                if !resolver_mutated {
                                                                    Ok((None, None))
                                                                } else if should_compact_resolver {
                                                                    encode_resolver_snapshot_zst_to_temp_file(
                                                                        &delta_resolver,
                                                                        staging_dir,
                                                                    )
                                                                    .map(|file| {
                                                                        (
                                                                            Some(std::sync::Arc::new(
                                                                                file,
                                                                            )),
                                                                            None,
                                                                        )
                                                                    })
                                                                } else {
                                                                    Ok((
                                                                        None,
                                                                        Some(DeltaResolverPatchPersist {
                                                                            changed_paths: changed_paths
                                                                                .clone(),
                                                                            prior_hashes:
                                                                                previous_changed_hashes
                                                                                    .clone(),
                                                                        }),
                                                                    ))
                                                                };
                                                            match (
                                                                snapshot_or_patch,
                                                                encode_seam_state_zst(
                                                                    &res_meta.seam_state,
                                                                ),
                                                                serialize_delta_limits_json(
                                                                    &limits,
                                                                ),
                                                                serialize_delta_usage_json(
                                                                    delta_usage,
                                                                ),
                                                            ) {
                                                                (
                                                                    Ok((
                                                                        resolver_snapshot_file,
                                                                        resolver_patch,
                                                                    )),
                                                                    Ok(seam_state_blob),
                                                                    Ok(limits_json),
                                                                    Ok(usage_json),
                                                                ) => (
                                                                    Some(DeltaGenerationPersist {
                                                                        resolver_snapshot_blob:
                                                                            None,
                                                                        resolver_patch,
                                                                        seam_state_blob,
                                                                        limits_json,
                                                                        usage_json,
                                                                        affected_file_deps,
                                                                        full_replace_file_state:
                                                                            false,
                                                                    }),
                                                                    resolver_snapshot_file,
                                                                ),
                                                                _ => (None, None),
                                                            }
                                                        } else {
                                                            (None, None)
                                                        };
                                                    let resolver_snapshot_rewritten = delta_persist
                                                        .is_some()
                                                        && resolver_snapshot_file.is_some();
                                                    // Drop Resolver & metadata BEFORE loading
                                                    // scoped prior edges so Resolver never
                                                    // coexists with Stage 3/4 structures.
                                                    drop(res_meta);
                                                    drop(delta_resolver);

                                                    match load_resolution_edges_for_paths_from_store(
                                                        &store,
                                                        &narrowed_paths_set,
                                                    ) {
                                                        Ok((prev_res_edges, prev_wired_to)) => {
                                                            let mut prev_edges =
                                                                prev_res_edges.edges;
                                                            prev_edges.extend(prev_wired_to);
                                                            let prev_resolution =
                                                                devmap_resolve::ResolutionResult {
                                                                    edges: prev_edges,
                                                                    receiver_types: std::collections::BTreeMap::new(),
                                                                    reexport_chains: std::collections::BTreeMap::new(),
                                                                    unresolved: prev_res_edges.unresolved,
                                                                };
                                                            let resolution =
                                                                devmap_resolve::ResolutionResult {
                                                                    edges: patch.new_edges,
                                                                    receiver_types: patch
                                                                        .receiver_types,
                                                                    reexport_chains: patch
                                                                        .reexport_chains,
                                                                    unresolved: patch
                                                                        .new_unresolved,
                                                                };
                                                            let mut prev_extractions =
                                                                prior_changed_extractions
                                                                    .unwrap_or_default();
                                                            prev_extractions.extend(
                                                                invalidated_extractions
                                                                    .iter()
                                                                    .cloned(),
                                                            );
                                                            prev_extractions.sort_by(|a, b| {
                                                                a.file_path.cmp(&b.file_path)
                                                            });
                                                            let mut scoped_extractions =
                                                                changed_extractions;
                                                            scoped_extractions
                                                                .extend(invalidated_extractions);
                                                            scoped_extractions.sort_by(|a, b| {
                                                                a.file_path.cmp(&b.file_path)
                                                            });
                                                            let extraction_snapshot =
                                                                delta_extract_progress.snapshot();
                                                            let narrowed_paths: Vec<String> =
                                                                narrowed_paths_set
                                                                    .into_iter()
                                                                    .collect();
                                                            delta_output =
                                                                Some(DeltaFastPathOutput {
                                                                    extractions: scoped_extractions,
                                                                    prev_extractions,
                                                                    extraction_snapshot,
                                                                    resolution,
                                                                    prev_resolution,
                                                                    files_resolved: target_count,
                                                                    usage: delta_usage,
                                                                    change_state: scanned_change,
                                                                    resolver_degraded_reason,
                                                                    narrowed_paths,
                                                                    delta_persist,
                                                                    resolver_snapshot_file,
                                                                    resolver_snapshot_rewritten,
                                                                });
                                                        }
                                                        Err(err) => {
                                                            progress.display.diagnostic(
                                                                    format_args!(
                                                                        "resolver delta: could not load scoped resolution edges from SQLite ({err}), falling back to full build"
                                                                    ),
                                                                );
                                                        }
                                                    }
                                                }
                                                Err(err) => {
                                                    progress.display.diagnostic(format_args!(
                                                            "resolver delta: delta resolution budget fallback ({err}), falling back to full build"
                                                        ));
                                                }
                                            }
                                        }
                                        None => {
                                            progress.display.diagnostic(format_args!(
                                                    "resolver delta: invalidated file missing from extraction cache, falling back to full build"
                                                ));
                                        }
                                    }
                                }
                                Err(err) => {
                                    progress.display.diagnostic(format_args!(
                                            "resolver delta: could not load resolution meta from SQLite ({err}), falling back to full build"
                                        ));
                                }
                            }
                        }
                        DeltaIndexOutcome::FallbackRequired(reason) => {
                            progress.display.diagnostic(format_args!(
                                "resolver delta: {reason}, falling back to full index"
                            ));
                        }
                    }
                }
                Err(err) => {
                    progress.display.diagnostic(format_args!(
                        "resolver delta: could not load resolver snapshot from SQLite ({err}), falling back to full index"
                    ));
                }
            }
        }
    }

    let delta_index_used = delta_output.is_some();
    let (
        mut extractions,
        mut prev_extractions_for_incremental,
        precomputed_clone_coverage,
        staging_db,
        extraction_snapshot,
        parse_budget,
        parse_failed_files,
        mut resolution,
        mut prev_resolution_for_incremental,
        files_resolved,
        streamed_reuse_meta,
        prior_reuse_digests,
        full_resolve,
        usage,
        change_state,
        resolver_degraded_reason,
        disabled_rung,
        budget_gaps,
        resolution_budget_json,
        lsp_report,
        lsp_file_enrichments,
        delta_narrowed_paths,
        all_blobs_match_binding,
        delta_persist,
        resolver_snapshot_file,
        streamed_delta_file_state,
        streamed_unresolved,
        resolver_snapshot_rewritten,
    ) = if let Some(delta) = delta_output {
        drop(scanned_hashes);
        drop(manifests);
        let parse_budget = delta.extraction_snapshot.budget_retry;
        if let Some(line) = parse_budget_diagnostic(&parse_budget) {
            progress.display.diagnostic(format_args!("{line}"));
        }
        let budget_gaps = delta.resolution.budget_gaps();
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
        let (delta_persist, resolver_snapshot_file) = if budget_gaps.is_empty() {
            (delta.delta_persist, delta.resolver_snapshot_file)
        } else {
            (None, None)
        };
        (
            delta.extractions,
            Some(delta.prev_extractions),
            None,
            None,
            delta.extraction_snapshot,
            parse_budget,
            // The slice cannot say which files of the tree failed to parse.
            None,
            BuildResolution::Owned(delta.resolution),
            Some(delta.prev_resolution),
            delta.files_resolved,
            StreamedReuseMetadata::default(),
            std::collections::BTreeMap::new(),
            false,
            delta.usage,
            Some(delta.change_state),
            delta.resolver_degraded_reason,
            false,
            budget_gaps,
            resolution_budget_json,
            None,
            std::collections::BTreeMap::new(),
            delta.narrowed_paths,
            true,
            delta_persist,
            resolver_snapshot_file,
            None,
            None,
            delta.resolver_snapshot_rewritten,
        )
    } else if !effective_lsp {
        // Streaming SQLite-staged + corpus-interned build path (cold `--full`,
        // initial builds, and non-LSP fallback rebuilds). Processes source
        // files in bounded 256-file batches so neither the full source corpus,
        // full `Vec<Extraction>`, nor owned `String`-heavy `ResolutionResult`
        // ever coexist in RAM.
        let total_files = scanned_hashes.hashes.len();
        progress.display.detail(&format!(
            "extracting {}",
            progress::count(total_files, "file")
        ));
        let extraction_progress =
            std::sync::Arc::new(devmap_extract::progress::FileProgress::default());
        progress
            .display
            .files("extracting", std::sync::Arc::clone(&extraction_progress));
        let interrupt = crate::interrupt::InterruptWatch::install();
        let mut staging_db = PayloadStagingDb::create_in_dir(staging_dir)?;
        let mut seam_state = devmap_resolve::resolver::SeamIndexState::default();
        let mut index_extractions: Vec<devmap_extract::Extraction> =
            Vec::with_capacity(total_files);
        let mut parse_failed_rows: Vec<serde_json::Value> = Vec::new();

        let extract_batches = |rows: StagedBatchSender| -> anyhow::Result<()> {
            let mut staged = 0usize;
            for batch in scanned_hashes.hashes.chunks(STAGE_EXTRACT_BATCH_FILES) {
                let batch_paths: Vec<String> = batch.iter().map(|(p, _)| p.clone()).collect();
                let batch_sources = devmap_extract::read_sources_for_paths(path, &batch_paths)?;
                let batch_extractions = if *full {
                    let refs: Vec<devmap_extract::FileRef<'_>> = batch_sources
                        .iter()
                        .map(|(file, source)| devmap_extract::FileRef {
                            path: file.as_str(),
                            source: source.as_str(),
                        })
                        .collect();
                    let (exts, report) = devmap_extract::extract_all_with_budgets(
                        &refs,
                        Some(&extraction_progress),
                        devmap_extract::ParseBudgets::default(),
                        Some(interrupt.cancel().flag()),
                    );
                    if report.was_cancelled() {
                        return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
                    }
                    exts
                } else {
                    devmap_store::extract_selective_from_sources(
                        &store,
                        &batch_sources,
                        Some(&extraction_progress),
                        Some(interrupt.cancel().flag()),
                    )?
                };
                drop(batch_sources);
                if let serde_json::Value::Array(rows) = parse_failed_files_json(&batch_extractions)
                {
                    parse_failed_rows.extend(rows);
                }
                let rows_of_batch = PreparedStagedBatch::prepare(staged, &batch_extractions)?;
                staged += batch_extractions.len();
                if !rows.send(rows_of_batch) {
                    // The writer stopped on an error, which staging reports.
                    break;
                }
                for ext in &batch_extractions {
                    seam_state.insert_file(ext);
                }
                index_extractions.extend(devmap_extract::into_index_projections(batch_extractions));
            }
            Ok(())
        };
        progress.timed("extract:files", || staging_db.append_while(extract_batches))?;
        // Parse trees and whole extractions are gone; the index is built next.
        devmap_store::release_freed_heap_pages();
        drop(scanned_hashes);
        if !interrupt.settle() {
            return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
        }
        let extraction_snapshot = extraction_progress.snapshot();
        let parse_budget = extraction_snapshot.budget_retry;
        if let Some(line) = parse_budget_diagnostic(&parse_budget) {
            progress.display.diagnostic(format_args!("{line}"));
        }
        let named_failures = parse_failed_rows.len();
        let parse_failed_files = serde_json::Value::Array(parse_failed_rows);
        if named_failures != extraction_snapshot.failed {
            anyhow::bail!(
                "extraction.failed is {} but {named_failures} extraction(s) are parse failures; \
                 refusing to persist a build whose named failures would not match the count",
                extraction_snapshot.failed
            );
        }

        let mut resolver = Resolver::new();
        progress.timed("resolver:index", || {
            resolver.index_project_manifests(&manifests);
            resolver.index_extractions(&index_extractions);
            // After `index_extractions`, which resets the set this extends.
            resolver.mark_go_dirs_incomplete(devmap_extract::go_dirs_with_unindexed_files(
                path,
                index_extractions.iter().map(|ext| ext.file_path.as_str()),
            ));
            Ok::<(), !>(())
        })?;
        // Release resolver-only index fields immediately before Stage 2 so
        // only lightweight liveness projections remain in RAM alongside
        // `Resolver`.
        let extractions: Vec<devmap_extract::Extraction> = index_extractions
            .into_iter()
            .map(devmap_extract::Extraction::into_liveness_projection)
            .collect();
        // The rows just dropped were allocated on the extraction threads, whose
        // arenas would keep them resident through the resolve.
        devmap_store::release_freed_heap_pages();
        let change_state = if *full {
            None
        } else {
            Some(progress.timed("affected:changes", || {
                changed_file_state(&store, &extractions)
            })?)
        };
        drop(manifests);
        progress.stage(
            2,
            format_args!("resolving {}", progress::count(extractions.len(), "file")),
        );
        let resolver_degraded_reason = resolver.degraded_reason();
        let disabled_rung = resolver_degraded_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("DEVMAP_DISABLE_RUNG"));
        let loaded = load_resolution_reuse(
            path,
            &store,
            &resolver,
            &extractions,
            change_state.as_ref(),
            *full,
            false,
            disabled_rung,
            &limits,
        )?;
        let LoadedReuse {
            files: reused_files,
            lsp_files: reused_lsp_files,
            usage: saved_usage,
            diagnostics: reuse_diagnostics,
            all_blobs_match_binding,
        } = loaded;
        drop(reused_lsp_files);
        for line in &reuse_diagnostics {
            progress.display.diagnostic(format_args!("{line}"));
        }
        drop(reuse_diagnostics);
        let mut reused_any = !reused_files.is_empty();
        let collect_deps = !disabled_rung && resolver.can_snapshot();
        let sidecar_writer = Stage2SidecarWriter::new(staging_dir, collect_deps)
            .map_err(|err| anyhow::anyhow!("stage 2 sidecar stream init failed: {err}"))?;
        let mut chunk_sink = InterningResolutionChunkSink::with_sidecar(sidecar_writer);
        let staged_file_count = staging_db.len();
        // Each chunk's extractions are freed beside the interned edges that
        // outlive them, which leaves whole free pages between the edges for the
        // rest of the resolve. Handing them back is worth a pass over the heap
        // now and then, not one a chunk.
        const CHUNKS_PER_HEAP_RELEASE: usize = 4;
        let load_chunk = |start: usize, count: usize| {
            if start > 0
                && (start / DEFAULT_RESOLUTION_CHUNK_SIZE).is_multiple_of(CHUNKS_PER_HEAP_RELEASE)
            {
                devmap_store::release_freed_heap_pages();
            }
            staging_db
                .load_extractions_range(start, count)
                .map_err(|err| err.to_string())
        };
        let mut summary = resolver
            .resolve_all_streaming_from_chunks_with_limits_reusing(
                staged_file_count,
                &seam_state,
                limits,
                &reused_files,
                DEFAULT_RESOLUTION_CHUNK_SIZE,
                load_chunk,
                &mut chunk_sink,
            )
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        drop(reused_files);
        if reuse_must_fall_back_streamed(
            reused_any,
            saved_usage.as_ref(),
            summary.has_budget_gaps,
            summary.budget,
            &limits,
        ) {
            let why = if !summary.has_budget_gaps {
                "reused files were not charged against the budget, and the last full \
                 resolve plus this edit can exceed it"
            } else {
                "a budget gap appeared while some files were reused"
            };
            progress.display.diagnostic(format_args!(
                "resolution reuse: {why}, so every file is resolved again"
            ));
            drop(summary);
            reused_any = false;
            chunk_sink
                .reset_for_retry()
                .map_err(|err| anyhow::anyhow!("stage 2 interning sink reset failed: {err}"))?;
            let empty_reused = std::collections::BTreeMap::new();
            summary = resolver
                .resolve_all_streaming_from_chunks_with_limits_reusing(
                    staged_file_count,
                    &seam_state,
                    limits,
                    &empty_reused,
                    DEFAULT_RESOLUTION_CHUNK_SIZE,
                    load_chunk,
                    &mut chunk_sink,
                )
                .map_err(|err| anyhow::anyhow!("{err}"))?;
        }

        let files_resolved = summary.files_resolved;
        let full_resolve = !reused_any;
        // Of the whole tree: this pass did not charge the files it reused.
        let usage = match saved_usage {
            Some(saved) if reused_any => saved.plus(summary.budget),
            _ => summary.budget,
        };
        let can_persist_delta =
            !disabled_rung && resolver.can_snapshot() && !summary.has_budget_gaps;

        // Stream-compress the Resolver snapshot to a temporary file and DROP
        // `resolver` IMMEDIATELY before finalizing/sorting the interned graph.
        let mut resolver_snapshot_file = if can_persist_delta {
            encode_resolver_snapshot_zst_to_temp_file(&resolver, staging_dir)
                .ok()
                .map(std::sync::Arc::new)
        } else {
            None
        };
        drop(resolver);

        let (interner, pool, raw_edges, sidecar_writer) = chunk_sink.into_parts_with_sidecar();
        let (unresolved_sidecar, delta_file_state) = sidecar_writer
            .finish()
            .map_err(|err| anyhow::anyhow!("stage 2 sidecar stream finish failed: {err}"))?;
        let unresolved_sidecar = std::sync::Arc::new(unresolved_sidecar);
        let mut streamed_delta_file_state = if resolver_snapshot_file.is_some() {
            delta_file_state.map(std::sync::Arc::new)
        } else {
            None
        };
        let mut delta_persist = if resolver_snapshot_file.is_some() {
            match (
                encode_seam_state_zst(&seam_state),
                serialize_delta_limits_json(&limits),
                serialize_delta_usage_json(usage),
            ) {
                (Ok(seam_state_blob), Ok(limits_json), Ok(usage_json)) => {
                    Some(DeltaGenerationPersist {
                        resolver_snapshot_blob: None,
                        resolver_patch: None,
                        seam_state_blob,
                        limits_json,
                        usage_json,
                        affected_file_deps: std::collections::BTreeMap::new(),
                        full_replace_file_state: true,
                    })
                }
                _ => None,
            }
        } else {
            None
        };
        if delta_persist.is_none() {
            resolver_snapshot_file = None;
            streamed_delta_file_state = None;
        }
        drop(seam_state);

        let interned_resolution = InternedResolutionResult::finalize_from_streamed(
            summary,
            interner,
            pool,
            raw_edges,
            Vec::new(),
        );
        let budget_gaps = unresolved_sidecar.analysis_summary().budget_gaps.clone();
        if !budget_gaps.is_empty() {
            delta_persist = None;
            resolver_snapshot_file = None;
            streamed_delta_file_state = None;
        }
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
        let clone_coverage = staging_db.clone_coverage();
        let streaming_snapshot_rewritten =
            delta_persist.is_some() && resolver_snapshot_file.is_some();
        (
            extractions,
            None,
            Some(clone_coverage),
            Some(staging_db),
            extraction_snapshot,
            parse_budget,
            Some(parse_failed_files),
            BuildResolution::Interned(interned_resolution),
            None,
            files_resolved,
            StreamedReuseMetadata::default(),
            std::collections::BTreeMap::new(),
            full_resolve,
            usage,
            change_state,
            resolver_degraded_reason,
            disabled_rung,
            budget_gaps,
            resolution_budget_json,
            None,
            std::collections::BTreeMap::new(),
            Vec::new(),
            all_blobs_match_binding,
            delta_persist,
            resolver_snapshot_file,
            streamed_delta_file_state,
            Some(unresolved_sidecar),
            streaming_snapshot_rewritten,
        )
    } else {
        // Only now, with the tree known to have moved, read source bytes and
        // pay for extraction.
        let scanned = progress.timed("scan:materialize_sources", || {
            scanned_hashes.materialize_tree(path)
        })?;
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
        if !interrupt.settle() {
            return Err(anyhow::Error::new(devmap_extract::BuildCancelled));
        }
        let extraction_snapshot = extraction_progress.snapshot();
        let parse_budget = extraction_snapshot.budget_retry;
        if let Some(line) = parse_budget_diagnostic(&parse_budget) {
            progress.display.diagnostic(format_args!("{line}"));
        }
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
        let devmap_extract::ScannedTree { sources, .. } = scanned;
        let lsp_sources = if effective_lsp {
            Some(sources)
        } else {
            drop(sources);
            None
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
        let change_state = if *full {
            None
        } else {
            Some(progress.timed("affected:changes", || {
                changed_file_state(&store, &extractions)
            })?)
        };
        drop(manifests);
        progress.stage(
            2,
            format_args!("resolving {}", progress::count(extractions.len(), "file")),
        );
        let resolver_degraded_reason = resolver.degraded_reason();
        let disabled_rung = resolver_degraded_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("DEVMAP_DISABLE_RUNG"));
        let loaded = load_resolution_reuse(
            path,
            &store,
            &resolver,
            &extractions,
            change_state.as_ref(),
            *full,
            effective_lsp,
            disabled_rung,
            &limits,
        )?;
        let LoadedReuse {
            files: reused_files,
            lsp_files: mut reused_lsp_files,
            usage: saved_usage,
            diagnostics: reuse_diagnostics,
            all_blobs_match_binding,
        } = loaded;
        for line in &reuse_diagnostics {
            progress.display.diagnostic(format_args!("{line}"));
        }
        drop(reuse_diagnostics);
        let mut reused_any = !reused_files.is_empty();
        // Capture prior reuse-blob digests only when `--lsp` is active so
        // standard builds write zero legacy `.json.zst` sidecars.
        let prior_reuse_digests = if effective_lsp && !disabled_rung {
            let digests = read_prior_reuse_digests(path);
            let _ = unbind_reuse_cache(path);
            digests
        } else {
            std::collections::BTreeMap::new()
        };
        let mut chunk_sink =
            DiskResolutionChunkSink::new(path, effective_lsp && !disabled_rung, effective_lsp)
                .map_err(|err| anyhow::anyhow!("stage 2 sidecar stream init failed: {err}"))?;
        let mut summary = resolver
            .resolve_all_streaming_with_limits_reusing(
                &extractions,
                limits,
                &reused_files,
                DEFAULT_RESOLUTION_CHUNK_SIZE,
                &mut chunk_sink,
            )
            .map_err(|err| anyhow::anyhow!("{err}"))?;
        drop(reused_files);
        if reuse_must_fall_back_streamed(
            reused_any,
            saved_usage.as_ref(),
            summary.has_budget_gaps,
            summary.budget,
            &limits,
        ) {
            let why = if !summary.has_budget_gaps {
                "reused files were not charged against the budget, and the last full \
                 resolve plus this edit can exceed it"
            } else {
                "a budget gap appeared while some files were reused"
            };
            progress.display.diagnostic(format_args!(
                "resolution reuse: {why}, so every file is resolved again"
            ));
            drop(summary);
            reused_any = false;
            reused_lsp_files.clear();
            chunk_sink
                .reset_for_retry()
                .map_err(|err| anyhow::anyhow!("stage 2 sidecar stream reset failed: {err}"))?;
            let empty_reused = std::collections::BTreeMap::new();
            summary = resolver
                .resolve_all_streaming_with_limits_reusing(
                    &extractions,
                    limits,
                    &empty_reused,
                    DEFAULT_RESOLUTION_CHUNK_SIZE,
                    &mut chunk_sink,
                )
                .map_err(|err| anyhow::anyhow!("{err}"))?;
        }
        let mut streamed_sidecars = chunk_sink
            .finish()
            .map_err(|err| anyhow::anyhow!("stage 2 sidecar stream finish failed: {err}"))?;

        let files_resolved = summary.files_resolved;
        let full_resolve = !reused_any;
        // Of the whole tree: this pass did not charge the files it reused.
        let usage = match saved_usage {
            Some(saved) if reused_any => saved.plus(summary.budget),
            _ => summary.budget,
        };
        let total_edges_streamed = summary.total_edges_streamed;
        let total_unresolved_streamed = summary.total_unresolved_streamed;
        let can_persist_delta =
            !disabled_rung && !effective_lsp && resolver.can_snapshot() && !summary.has_budget_gaps;

        // Stream-compress the Resolver snapshot to a temporary file and DROP
        // `resolver` IMMEDIATELY as soon as the final chunk finishes — BEFORE
        // reading back the streamed edges/unresolved arrays — so `Resolver`
        // and the full resolved graph never coexist in memory.
        let mut resolver_snapshot_file = if can_persist_delta {
            encode_resolver_snapshot_zst_to_temp_file(&resolver, staging_dir)
                .ok()
                .map(std::sync::Arc::new)
        } else {
            None
        };
        drop(resolver);

        let mut delta_persist = if resolver_snapshot_file.is_some() {
            let file_index_deps = streamed_sidecars
                .read_file_index_deps()
                .map_err(|err| anyhow::anyhow!("stage 2 streamed deps read failed: {err}"))?;
            let seam_state =
                devmap_resolve::resolver::SeamIndexState::from_extractions(&extractions);
            match (
                encode_seam_state_zst(&seam_state),
                serialize_delta_limits_json(&limits),
                serialize_delta_usage_json(usage),
            ) {
                (Ok(seam_state_blob), Ok(limits_json), Ok(usage_json)) => {
                    Some(DeltaGenerationPersist {
                        resolver_snapshot_blob: None,
                        resolver_patch: None,
                        seam_state_blob,
                        limits_json,
                        usage_json,
                        affected_file_deps: file_index_deps,
                        full_replace_file_state: true,
                    })
                }
                _ => None,
            }
        } else {
            None
        };
        if delta_persist.is_none() {
            resolver_snapshot_file = None;
        }
        let (raw_edges, raw_unresolved, streamed_reuse_meta) = streamed_sidecars
            .read_edges_and_unresolved(total_edges_streamed, total_unresolved_streamed)
            .map_err(|err| anyhow::anyhow!("stage 2 streamed edges read failed: {err}"))?;
        let mut resolution = summary.finalize(raw_edges, raw_unresolved);
        let budget_gaps = resolution.budget_gaps();
        if !budget_gaps.is_empty() {
            delta_persist = None;
            resolver_snapshot_file = None;
        }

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
        let mut lsp_file_enrichments = std::collections::BTreeMap::new();
        if effective_lsp {
            progress.display.detail("language-server pass (opt-in)");
            let applied = apply_reused_lsp_blobs(&mut resolution, &reused_lsp_files);
            let skip_files: std::collections::BTreeSet<String> =
                reused_lsp_files.keys().cloned().collect();
            drop(reused_lsp_files);
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let sources_vec = lsp_sources.expect("--lsp retained the scanned sources");
            let sources: std::collections::BTreeMap<String, String> =
                sources_vec.into_iter().collect();
            let mut lsp_config = devmap_resolve::lsp::LspEnrichmentConfig::default();
            if let Some(secs) = lsp_timeout {
                let budget = std::time::Duration::from_secs(*secs);
                lsp_config.pass_budget = budget;
                lsp_config.load_budget = lsp_config.load_budget.min(budget);
            }
            if let Some(mb) = lsp_memory_mb {
                lsp_config.memory_cap_bytes = (*mb > 0).then(|| mb.saturating_mul(1024 * 1024));
            }
            if let Some(max_files) = lsp_max_files {
                lsp_config.file_budget = *max_files;
            }
            let lsp_outcome = progress.timed("resolve:lsp", || {
                Ok::<_, anyhow::Error>(
                    devmap_resolve::lsp::enrich_with_language_servers_with_reuse(
                        path,
                        &extractions,
                        &sources,
                        &mut resolution,
                        &lsp_config,
                        &skip_files,
                        &cancel,
                    ),
                )
            })?;
            let mut report = lsp_outcome.report;
            report.edges_added += applied.edges_reused;
            report.sites_resolved += applied.sites_reused;
            lsp_file_enrichments = lsp_outcome.file_enrichments;
            for line in report.status_lines() {
                progress.display.diagnostic(format_args!("{line}"));
            }
            // The totals above include work re-applied from the cache; keep the
            // reused share with them so the JSON can tell it from fresh work.
            lsp_report = Some((report, applied));
            drop(sources);
        } else {
            drop(reused_lsp_files);
        }
        (
            extractions,
            None,
            None,
            None,
            extraction_snapshot,
            parse_budget,
            Some(parse_failed_files),
            BuildResolution::Owned(resolution),
            None,
            files_resolved,
            streamed_reuse_meta,
            prior_reuse_digests,
            full_resolve,
            usage,
            change_state,
            resolver_degraded_reason,
            disabled_rung,
            budget_gaps,
            resolution_budget_json,
            lsp_report,
            lsp_file_enrichments,
            Vec::new(),
            all_blobs_match_binding,
            delta_persist,
            resolver_snapshot_file,
            None,
            None,
            can_persist_delta,
        )
    };
    progress.stage(
        3,
        format_args!(
            "analyzing {}",
            progress::count(resolution.edges_len(), "resolved edge")
        ),
    );
    let narrowed_affected: Vec<String> = if delta_index_used {
        delta_narrowed_paths
    } else if !*full
        && !full_resolve
        && change_state
            .as_ref()
            .is_some_and(|state| state.can_narrow_write)
        && !streamed_reuse_meta.produced_paths.is_empty()
        && streamed_reuse_meta.produced_paths.len() * 2 < extractions.len()
    {
        streamed_reuse_meta.produced_paths.clone()
    } else {
        Vec::new()
    };

    // The refusal count reaches the analysis, not just stderr. A file
    // discovery turned away has no `Extraction`, so nothing computed
    // from that slice can see it — and the one thing that most needs to
    // is the dead-code pass, because the file never read may hold the
    // only call to a symbol this build is about to call dead. The
    // persisted `AnalysisSummary` carries the degraded status onward, so
    // a later `devmap manifest` reading the store inherits it rather
    // than recomputing a clean answer. The inventory is the one taken
    // beside the scan, manifests included.
    let explicit_deleted = split_csv(deleted);
    let explicit_affected = split_csv(affected_flag);
    let mut incremental_analysis_used = false;
    let mut scoped_resolution_slice = delta_index_used;
    let materialize_full_corpus = |extractions: &mut Vec<devmap_extract::Extraction>,
                                   resolution: &mut BuildResolution,
                                   scoped_resolution_slice: &mut bool,
                                   affected_paths: &[String]|
     -> anyhow::Result<()> {
        if !*scoped_resolution_slice {
            return Ok(());
        }
        let affected_set: std::collections::BTreeSet<String> =
            affected_paths.iter().cloned().collect();
        let (mut res_edges, _prev_wired_to) = load_resolution_edges_from_store(&store)
            .map_err(|err| anyhow::anyhow!("lazy full-corpus resolution load failed: {err}"))?;
        // Per-file state holds no edge whose source is not a file, and what
        // is assembled here is written back as the whole graph.
        res_edges.restore_contract_nodes(&contract_artifacts);
        let (new_edges, new_unresolved, receiver_types, reexport_chains) = match resolution {
            BuildResolution::Owned(res) => (
                std::mem::take(&mut res.edges),
                std::mem::take(&mut res.unresolved),
                std::mem::take(&mut res.receiver_types),
                std::mem::take(&mut res.reexport_chains),
            ),
            BuildResolution::Interned(_) => {
                *scoped_resolution_slice = false;
                return Ok(());
            }
        };
        let patch = devmap_resolve::resolver::DeltaResolutionPatch {
            removed_or_target: affected_set,
            new_edges,
            new_unresolved,
            receiver_types,
            reexport_chains,
            usage,
        };
        let partial_res = res_edges.apply_delta(patch);
        *resolution = BuildResolution::Owned(res_edges.finish_into(partial_res));

        let mut full_extractions = load_analysis_extractions_from_store(&store)
            .map_err(|err| anyhow::anyhow!("lazy full-corpus extraction load failed: {err}"))?;
        let mut updated_by_path: std::collections::HashMap<String, devmap_extract::Extraction> =
            std::mem::take(extractions)
                .into_iter()
                .map(|e| (e.file_path.clone(), e))
                .collect();
        for slot in &mut full_extractions {
            if let Some(updated) = updated_by_path.remove(&slot.file_path) {
                *slot = updated;
            }
        }
        if !updated_by_path.is_empty() {
            full_extractions.extend(updated_by_path.into_values());
        }
        *extractions = full_extractions;
        *scoped_resolution_slice = false;
        Ok(())
    };
    let (mut analysis, architecture) = if delta_index_used
        && !*full
        && !effective_lsp
        && resolver_degraded_reason.is_none()
        && budget_gaps.is_empty()
    {
        let prev_extractions = prev_extractions_for_incremental.take();
        let prev_resolution = prev_resolution_for_incremental.take();
        let prev_analysis = store.latest_analysis().ok().flatten();
        let prev_arch = store.latest_architecture().ok().flatten();
        if let (Some(prev_ext), Some(prev_res), Some(prev_ana), Some(prev_arch)) =
            (prev_extractions, prev_resolution, prev_analysis, prev_arch)
        {
            let manifest_changed = store
                .latest_package_manifests()
                .map(|prev_pkg| prev_pkg.fingerprint != package_manifests.fingerprint)
                .unwrap_or(true);
            let affected_set: std::collections::BTreeSet<String> =
                narrowed_affected.iter().cloned().collect();
            let deleted_set: std::collections::BTreeSet<String> =
                explicit_deleted.iter().cloned().collect();
            // A scoped write compares only the re-resolved files, so it is
            // refused where every row must be compared. Settled here, while the
            // full corpus can still be loaded. A tree whose previous analysis
            // counted a failed parse is left on the full load.
            let scope_is_writable = explicit_affected.is_empty()
                && !*verify_rows
                && all_blobs_match_binding
                && !narrowed_affected.is_empty()
                && prev_ana
                    .partial_causes
                    .as_ref()
                    .is_none_or(|causes| causes.parse_failed == 0)
                && store.digests_account_for_live_rows()?;
            let scoped_result = if scope_is_writable {
                if let BuildResolution::Owned(scoped_res) = &resolution {
                    progress.timed("analyze:incremental", || {
                        Ok::<_, !>(
                            devmap_analyze::try_analyze_incremental_scoped(
                                devmap_analyze::ScopedIncrementalAnalysisInput {
                                    prev_extractions: &prev_ext,
                                    prev_resolution: &prev_res,
                                    prev_analysis: &prev_ana,
                                    new_extractions: &extractions,
                                    new_resolution: scoped_res,
                                    discovery: discovery_inventory.coverage(),
                                    total_files: prev_ana.total_files,
                                    affected_files: &affected_set,
                                    deleted_files: &deleted_set,
                                    full: *full,
                                    manifest_changed,
                                },
                            )
                            .ok()
                            .and_then(|outcome| {
                                let arch = devmap_store::architecture::try_derive_generation_architecture_incremental(
                                    0,
                                    &prev_arch,
                                    &prev_ext,
                                    &extractions,
                                    &prev_res,
                                    scoped_res,
                                    outcome.summary.total_files,
                                    &affected_set,
                                    &deleted_set,
                                    outcome.communities_changed || manifest_changed,
                                )?;
                                Some((outcome, arch))
                            }),
                        )
                    })?
                } else {
                    None
                }
            } else {
                None
            };
            if let Some((outcome, arch)) = scoped_result {
                incremental_analysis_used = outcome.incremental;
                drop(prev_ext);
                drop(prev_res);
                drop(prev_ana);
                drop(prev_arch);
                (outcome.summary, arch)
            } else {
                // Lazy full-corpus fallback: materialize full extractions and
                // resolution from SQLite only when scoped incremental analysis
                // or architecture cannot handle this edit.
                progress.timed("analyze:lazy_full_load", || {
                    materialize_full_corpus(
                        &mut extractions,
                        &mut resolution,
                        &mut scoped_resolution_slice,
                        &narrowed_affected,
                    )
                })?;
                let outcome = progress.timed("analyze:incremental", || {
                    Ok::<_, !>(devmap_analyze::analyze_incremental_view(
                        devmap_analyze::IncrementalAnalysisInput {
                            prev_extractions: &prev_ext,
                            prev_resolution: &prev_res,
                            prev_analysis: &prev_ana,
                            new_extractions: &extractions,
                            new_resolution: &resolution,
                            discovery: discovery_inventory.coverage(),
                            packages: Some(&package_manifests),
                            affected_files: &affected_set,
                            deleted_files: &deleted_set,
                            full: *full,
                            manifest_changed,
                        },
                        precomputed_clone_coverage.clone(),
                    ))
                })?;
                incremental_analysis_used = outcome.incremental;
                let arch = progress.timed("analyze:architecture", || {
                    Ok::<_, !>(
                        devmap_store::architecture::derive_generation_architecture_incremental_view(
                            0,
                            &prev_arch,
                            &prev_ext,
                            &extractions,
                            &prev_res,
                            &resolution,
                            &outcome.summary,
                            &affected_set,
                            &deleted_set,
                            outcome.communities_changed || manifest_changed,
                        ),
                    )
                })?;
                // Release previous generation payloads immediately before Stage 4 persist.
                drop(prev_ext);
                drop(prev_res);
                drop(prev_ana);
                drop(prev_arch);
                (outcome.summary, arch)
            }
        } else {
            materialize_full_corpus(
                &mut extractions,
                &mut resolution,
                &mut scoped_resolution_slice,
                &narrowed_affected,
            )?;
            let summary = devmap_analyze::analyze_with_packages_view(
                &extractions,
                &resolution,
                discovery_inventory.coverage(),
                Some(&package_manifests),
                precomputed_clone_coverage.clone(),
            );
            let arch = devmap_store::architecture::derive_generation_architecture_view(
                0,
                &extractions,
                &resolution,
                &summary,
            );
            (summary, arch)
        }
    } else {
        drop(prev_extractions_for_incremental);
        drop(prev_resolution_for_incremental);
        materialize_full_corpus(
            &mut extractions,
            &mut resolution,
            &mut scoped_resolution_slice,
            &narrowed_affected,
        )?;
        let summary = if let Some(ref unresolved_sidecar) = streamed_unresolved {
            let site_lookup = |queries: &[(&str, &str, &str)]| {
                staging_db
                    .as_ref()
                    .map(|staged| staged.lookup_call_site_bytes_batch(queries))
                    .unwrap_or_else(|| vec![None; queries.len()])
            };
            devmap_analyze::analyze_with_packages_streaming(
                &extractions,
                &resolution,
                unresolved_sidecar.analysis_summary(),
                staging_db
                    .as_ref()
                    .map(|_| &site_lookup as devmap_analyze::liveness::SiteByteLookup<'_>),
                discovery_inventory.coverage(),
                Some(&package_manifests),
                precomputed_clone_coverage.clone(),
            )
        } else {
            devmap_analyze::analyze_with_packages_view(
                &extractions,
                &resolution,
                discovery_inventory.coverage(),
                Some(&package_manifests),
                precomputed_clone_coverage.clone(),
            )
        };
        let arch = devmap_store::architecture::derive_generation_architecture_view(
            0,
            &extractions,
            &resolution,
            &summary,
        );
        (summary, arch)
    };
    // What the resolver knows about its own run and the analysis cannot see: a
    // rung switched off (`DEVMAP_DISABLE_RUNG`) makes a measurement, not a map,
    // and Rust files that carry payloads from before the scope facts abstain.
    // The persisted status says so, so neither can pass as a complete store.
    if let Some(reason) = resolver_degraded_reason {
        progress.display.diagnostic(format_args!("{reason}"));
        analysis.qualify(&reason);
    }

    let narrowed_affected_len = narrowed_affected.len();
    let trust_affected_resolution_scope = !*full
        && !full_resolve
        && !effective_lsp
        && explicit_affected.is_empty()
        && !narrowed_affected.is_empty()
        && all_blobs_match_binding;
    let can_save_delta = !disabled_rung && !effective_lsp && budget_gaps.is_empty();
    let streamed_tier_counts = streamed_unresolved
        .as_ref()
        .map(|s| s.analysis_summary().tier_counts);
    let sidecars = GenerationSidecars {
        resolver_snapshot_file: if can_save_delta {
            resolver_snapshot_file
        } else {
            None
        },
        streamed_delta_file_state: if can_save_delta {
            streamed_delta_file_state
        } else {
            None
        },
        streamed_unresolved,
    };
    let repo_root = path
        .canonicalize()
        .ok()
        .map(|root| root.to_string_lossy().into_owned());
    let is_cold_or_full_write = !scoped_resolution_slice
        && (*full || store.latest_generation_id().ok().flatten().is_none());
    let (precomputed_intel, precomputed_arch_history, staged_summaries) = if is_cold_or_full_write {
        let deleted_set: std::collections::HashSet<&str> =
            explicit_deleted.iter().map(String::as_str).collect();
        let known_files_set: std::collections::BTreeSet<&str> = extractions
            .iter()
            .filter(|ext| !deleted_set.contains(ext.file_path.as_str()))
            .map(|ext| ext.file_path.as_str())
            .collect();
        let symbol_sizes = {
            let mut records = Vec::new();
            for ext in &extractions {
                if deleted_set.contains(ext.file_path.as_str()) {
                    continue;
                }
                for symbol in &ext.symbols {
                    if symbol.kind == devmap_extract::model::SymbolKind::File {
                        continue;
                    }
                    records.push(devmap_analyze::SymbolSizeRecord {
                        file_path: ext.file_path.clone(),
                        symbol_name: symbol.name.clone(),
                        qualified_name: symbol.qualified_name.clone(),
                        kind: symbol.kind,
                        span_start: symbol.span.start_byte,
                        span_end: symbol.span.end_byte,
                        is_exported: symbol.is_exported,
                        body_nodes: symbol.body_signature.map(|sig| sig.nodes),
                        is_test_scoped: symbol.is_test_scoped,
                    });
                }
            }
            records
        };
        let staged_summaries = if staging_db.is_some() {
            let mut live_files = Vec::with_capacity(known_files_set.len());
            let mut live_symbol_names = std::collections::BTreeSet::new();
            let mut parse_failed = 0i64;
            for ext in &extractions {
                if deleted_set.contains(ext.file_path.as_str()) {
                    continue;
                }
                if ext.is_parse_failure() {
                    parse_failed += 1;
                }
                let display_language = if ext.language == "c" {
                    devmap_extract::model::code_language_of(&ext.language, &ext.engine).to_string()
                } else {
                    ext.language.clone()
                };
                live_files.push(devmap_store::summary_snapshot::SummaryFileInput {
                    path: ext.file_path.clone(),
                    language: ext.language.clone(),
                    display_language,
                    is_clean: matches!(
                        ext.parse_outcome,
                        devmap_extract::model::ParseOutcome::Clean
                    ),
                    is_call_blind: devmap_extract::model::is_call_blind(
                        &ext.language,
                        &ext.engine,
                        &ext.parse_outcome,
                    ),
                });
                for sym in &ext.symbols {
                    live_symbol_names.insert(sym.name.clone());
                }
            }
            Some(devmap_store::StagedBuildSummaries {
                live_files,
                live_symbol_names,
                parse_failed,
            })
        } else {
            None
        };
        let boundary_cfg = repo_root
            .as_deref()
            .map(|root| std::path::Path::new(root).join(".devcouncil/boundaries.toml"))
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|text| devmap_analyze::BoundaryConfig::from_toml(&text).ok());
        let arch_min_conf = boundary_cfg
            .as_ref()
            .and_then(|cfg| cfg.defaults.min_confidence)
            .unwrap_or(devmap_analyze::DEFAULT_SUBSYSTEM_MIN_CONFIDENCE);
        let package_roots: Vec<String> = package_manifests
            .non_root_packages()
            .into_iter()
            .map(|pkg| pkg.root_dir.clone())
            .filter(|dir| !dir.is_empty() && dir != ".")
            .collect();
        let layer_ranks: std::collections::BTreeMap<String, i32> = architecture
            .layers
            .iter()
            .map(|l| (l.layer_name.clone(), l.rank))
            .collect();
        let subsystem_layers: std::collections::BTreeMap<String, String> = architecture
            .subsystems
            .iter()
            .map(|s| (s.subsystem_id.clone(), s.layer_name.clone()))
            .collect();
        let arch_ctx = devmap_analyze::ArchContext {
            granularity: boundary_cfg
                .as_ref()
                .and_then(|cfg| cfg.defaults.granularity)
                .unwrap_or_default(),
            package_roots,
            subsystem_layers,
            layer_ranks,
            default_layer_checks: boundary_cfg
                .as_ref()
                .and_then(|cfg| cfg.defaults.default_layer_checks)
                .unwrap_or(true),
        };
        // Precompute graph intel and architecture history counts on Rayon
        // *before* acquiring the SQLite connection mutex (upholding write.rs's
        // no-work-stealing-under-mutex invariant).
        let (intel, arch_history) = progress.timed("analyze:intel", || {
            let (intel, arch_summary) = rayon::join(
                || {
                    devmap_analyze::compute_precomputed_intel_view(
                        &resolution,
                        &known_files_set,
                        &symbol_sizes,
                    )
                },
                || {
                    devmap_analyze::analyze_architecture_with_context_view(
                        &resolution,
                        boundary_cfg.as_ref(),
                        arch_min_conf,
                        0,
                        &arch_ctx,
                    )
                },
            );
            Ok::<_, !>((
                intel,
                (
                    arch_summary.subsystem_cycles_total as i64,
                    arch_summary.boundary_violations_total as i64,
                    arch_summary.cross_subsystem_edges_total as i64,
                ),
            ))
        })?;
        (Some(intel), Some(arch_history), staged_summaries)
    } else {
        (None, None, None)
    };
    let opts = GenerationWriteOpts {
        affected_paths: if *full {
            // `--full` overrides both: an empty list is the
            // full-rewrite signal and must not be narrowed by a stale
            // `--affected` from the caller.
            Vec::new()
        } else if !explicit_affected.is_empty() {
            // An explicit --affected list wins; otherwise narrow the store
            // write to the files that changed content hashes or failed reuse
            // validation. Empty means a full rewrite.
            explicit_affected
        } else {
            narrowed_affected
        },
        deleted_paths: explicit_deleted,
        // Canonical, so a query process resolves node paths against a
        // real absolute root rather than whatever `.` meant at build time.
        repo_root,
        build_started: Some(build_started),
        discovery_refusals: Some(discovery_inventory.refusals),
        over_limit: Some(discovery_inventory.over_limit),
        unindexed_manifests: Some(discovery_inventory.unindexed_manifests),
        package_manifests: Some(package_manifests),
        architecture: Some(architecture),
        precomputed_intel,
        verify_every_row: *verify_rows,
        delta_state: if can_save_delta { delta_persist } else { None },
        staged_summaries,
        precomputed_arch_history,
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
    store.set_trust_affected_resolution_scope(trust_affected_resolution_scope);
    store.set_scoped_resolution_slice(scoped_resolution_slice);
    let gen_id = progress.timed_split("persist:write", || {
        let write_res = if let Some(staged) = staging_db.as_ref() {
            store.save_generation_staged_with_policy(
                &extractions,
                &resolution,
                &analysis,
                opts,
                sidecars,
                &head_sha,
                Some(&excluded_by_policy),
                Some(&policy_rule_set),
                staged,
            )
        } else {
            store.save_generation_view_with_policy(
                &extractions,
                &resolution,
                &analysis,
                opts,
                sidecars,
                &head_sha,
                Some(&excluded_by_policy),
                Some(&policy_rule_set),
            )
        };
        write_res.map(|(gen_id, spent)| {
            let parts = spent
                .parts()
                .into_iter()
                .map(|(label, seconds)| (label.to_string(), seconds))
                .collect();
            (gen_id, parts)
        })
    })?;
    // Remove temporary SQLite staging file immediately after the generation
    // commits (and before `std::mem::forget` at exit).
    drop(staging_db);
    // Standard builds persist SQLite delta metadata (`delta_resolution_meta` +
    // `delta_file_state`) inside the transaction above and atomically write the
    // digest-bound `resolver-snapshot.bin.zst` sidecar beside `devmap.sqlite`.
    if disabled_rung {
        // Never write or bind degraded blobs from a `DEVMAP_DISABLE_RUNG` run
        // into the reuse cache; unbind any prior binding so the next build
        // resolves every file cleanly.
        if let Err(error) = unbind_reuse_cache(path) {
            progress.display.diagnostic(format_args!(
                "resolution reuse: could not unbind reuse cache during degraded build: {error}"
            ));
        }
    } else if effective_lsp {
        if let Err(error) = progress.timed("persist:reuse_cache", || {
            persist_resolution_reuse_prewritten(
                path,
                &store,
                gen_id,
                &extractions,
                &prior_reuse_digests,
                &streamed_reuse_meta.written_digests,
                streamed_reuse_meta.reuse_blob_error.as_deref(),
                &limits,
                usage,
            )?;
            persist_lsp_reuse_with_deps(
                path,
                &extractions,
                &streamed_reuse_meta.lsp_index_deps,
                &lsp_file_enrichments,
            )?;
            Ok::<(), String>(())
        }) {
            progress.display.diagnostic(format_args!(
                "resolution reuse: the generation was committed but the LSP reuse cache was not updated: {error}"
            ));
        }
    } else {
        // Clean up any stale legacy epoch directories without creating new ones.
        let _ = remove_old_reuse_epochs(path);
    }
    drop(streamed_reuse_meta);
    drop(prior_reuse_digests);

    // Every generation carries a full carry-forward copy of the
    // repository. Without this the store grows by O(repository size)
    // per build forever (SC1) — the daemon and the CLI both commit
    // generations, so both must bound retention. On narrow delta builds
    // below `DELTA_PRUNE_HIGH_WATER`, defer pruning and vacuum (unless
    // freelist already exceeds threshold) so 1-file edits skip unnecessary
    // maintenance passes while keeping total store size strictly bounded.
    let skip_delta_maintenance = delta_index_used
        && narrowed_affected_len > 0
        && narrowed_affected_len * 2 < analysis.total_files
        && store.generation_count()? <= devmap_store::DELTA_PRUNE_HIGH_WATER;
    if !skip_delta_maintenance {
        progress.timed("persist:prune_generations", || {
            let pinned_owned = devmap_store::resolve_base_branch_head_shas(path);
            let pinned_refs: Vec<&str> = pinned_owned.iter().map(String::as_str).collect();
            store.prune_generations_keeping(GENERATION_RETENTION, &pinned_refs)
        })?;
        // After the generations go, drop cached extractions none of the
        // survivors reference (SC7). Order matters: this reads
        // generation_files, so it must see the pruned set.
        progress.timed("persist:prune_extractions", || {
            store.prune_extraction_cache()
        })?;
    }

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
    let vacuum = if !skip_delta_maintenance || store.freelist_needs_vacuum_without_checkpoint()? {
        Some(progress.timed("persist:vacuum", || vacuum(&store, path, progress))?)
    } else {
        None
    };
    // The history row was written inside the save transaction, before the
    // commit and the prunes above. Close its `build_ms` over the whole locked
    // build. The value already stored is a true lower bound, so a failure here
    // is said and the build still succeeds.
    if let Err(error) = store.finalize_build_ms(gen_id, build_started) {
        progress.display.diagnostic(format_args!(
            "build_history: could not extend build_ms over the prunes and vacuum: {error:#}"
        ));
    }
    // The last write of the build. A failure costs the next one a full check.
    if let Err(error) = store.renew_fts_watermark() {
        progress.display.diagnostic(format_args!(
            "search index: could not renew the integrity watermark: {error}"
        ));
    }
    // Report what the reclaim decided, not just how long it took. A
    // decline and a reclaim-that-reclaimed-nothing both take ~0 ms and
    // leave the same file behind, so the duration alone cannot tell a
    // healthy store from one growing without bound.
    if let Some(vacuum) = vacuum {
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
    } else {
        progress.note(format_args!(
            "reclaim: deferred on narrow delta build (under retention and freelist thresholds)"
        ));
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
    if scoped_resolution_slice {
        if emit_output && (cli.json || cli.verbose) {
            let counts = store.latest_unresolved_class_counts()?;
            builtin_calls = counts.get("builtin").copied().unwrap_or(0);
            host_global_calls = counts.get("host_global").copied().unwrap_or(0);
            local_binding_calls = counts.get("local_binding").copied().unwrap_or(0);
            external_calls = counts.get("external").copied().unwrap_or(0);
            uninferred_receiver_calls = counts.get("uninferred_receiver").copied().unwrap_or(0);
            unresolved_member_calls = counts.get("unresolved_member").copied().unwrap_or(0);
            no_namesake_calls = counts.get("no_namesake").copied().unwrap_or(0);
            module_path_calls = counts.get("module_path").copied().unwrap_or(0);
            unattributed_calls = counts.get("unresolved").copied().unwrap_or(0);
        }
    } else if let Some(counts) = streamed_tier_counts {
        builtin_calls = counts.builtin;
        host_global_calls = counts.host_global;
        local_binding_calls = counts.local_binding;
        external_calls = counts.external;
        uninferred_receiver_calls = counts.uninferred_receiver;
        unresolved_member_calls = counts.unresolved_member;
        no_namesake_calls = counts.no_namesake;
        module_path_calls = counts.module_path;
        unattributed_calls = counts.unattributed;
    } else {
        for reference in resolution.unresolved_iter() {
            match reference.class {
                UnresolvedClassRef::Builtin => builtin_calls += 1,
                UnresolvedClassRef::HostGlobal { .. } => host_global_calls += 1,
                UnresolvedClassRef::LocalBinding => local_binding_calls += 1,
                UnresolvedClassRef::External { .. } => external_calls += 1,
                UnresolvedClassRef::UninferredReceiver => uninferred_receiver_calls += 1,
                UnresolvedClassRef::UnresolvedMember => unresolved_member_calls += 1,
                UnresolvedClassRef::NoNamesake => no_namesake_calls += 1,
                UnresolvedClassRef::ModulePath => module_path_calls += 1,
                UnresolvedClassRef::Unresolved => unattributed_calls += 1,
            }
        }
    }

    if let Some(record) = source_identities {
        write_source_identities(progress, record, gen_id);
    }
    let store = if let Some(staged) = staged_seed.take() {
        // The staged store holds this lane's own generation, so its CSR is
        // written from it, strictly, before placement; the donor's would be
        // another generation.
        store.write_latest_csr_sidecar_strict()?;
        drop(store);
        staged.commit(progress, false)?
    } else if let Some(fresh) = fresh_store.take() {
        store.write_latest_csr_sidecar_strict()?;
        drop(store);
        fresh.commit()?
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
    // A full build holds every extraction and hands its list down. A delta build
    // read part of the tree, so its list is the generation's own coverage rows,
    // the ones `devmap status` reports.
    let parse_failed_files = match parse_failed_files {
        Some(listed) => listed,
        None => stored_parse_failed_json(&store, gen_id)?,
    };
    let parse_failed_count = parse_failed_files.as_array().map_or(0, Vec::len);
    if cli.json {
        let mut result = serde_json::json!({
                "generation_id": gen_id,
                "file_progress": { "scan": scan_snapshot, "extraction": extraction_snapshot, "delta": file_delta },
                "files_indexed": analysis.total_files,
                "files_resolved": files_resolved,
                "delta_index_used": delta_index_used,
                "incremental_analysis": incremental_analysis_used,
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
                "lsp": lsp_report.as_ref().map(|(report, reused)| {
                    serde_json::json!({
                        "edges_added": report.edges_added,
                        "sites_resolved": report.sites_resolved,
                        "sites_left_unresolved": report.sites_left_unresolved,
                        // Never asked about; they are among those left unresolved.
                        "sites_shadowed": report.sites_shadowed,
                        // The part of this build's language-server work taken
                        // from the reuse cache: files not asked about again,
                        // and how much of `edges_added` and `sites_resolved`
                        // came from them.
                        "reused_files": reused.files_reused,
                        "reused_edges": reused.edges_reused,
                        "reused_sites": reused.sites_reused,
                        "servers": report.servers.iter().map(lsp_server_json).collect::<Vec<_>>(),
                        "skipped_languages": report
                            .skipped_languages
                            .iter()
                            .map(lsp_skipped_language_json)
                            .collect::<Vec<_>>(),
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
        // Every file of the tree that failed to parse, in path order. A full
        // build read them all, so there they are the ones
        // `file_progress.extraction.failed` counts; a delta build also lists
        // those it did not read again. An empty array when there is none, so a
        // reader can tell "none failed" from "this build did not say".
        // Absent on the unchanged early return, which extracts nothing.
        result["parse_failed_files"] = parse_failed_files;
        if let Some(stats) = store.last_persist_stats() {
            let extraction_json_decodes =
                store.latest_extraction_for_path_calls() + store.latest_extractions_rows_decoded();
            result["persist_fast_path"] = serde_json::json!({
                "scoped_digests": stats.scoped_digests,
                "edge_snapshot_patched": stats.edge_snapshot_patched,
                "dead_symbols_carried": stats.dead_symbols_carried,
                "architecture_carried": stats.architecture_carried,
                "summary_snapshot_carried": stats.summary_snapshot_carried,
                "intel_carried": stats.intel_carried,
                "packages_carried": stats.packages_carried,
                "scoped_stage2_stage3": scoped_resolution_slice,
                "delta_file_state_rows_decoded": store.delta_file_state_rows_decoded(),
                "extraction_json_decodes": extraction_json_decodes,
                "resolver_snapshot_rewritten": resolver_snapshot_rewritten,
                "streamed_attribution_and_summary": stats.streamed_attribution_and_summary,
                "streamed_resolver_snapshot_sidecar": stats.streamed_resolver_snapshot_sidecar,
                "streamed_delta_file_state": stats.streamed_delta_file_state,
            });
        }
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
                // Not `extractions`, which a narrowed build fills with only the
                // files it read.
                progress::count(analysis.total_files, "file")
            ),
        ];
        if parse_failed_count > 0 {
            summary.push(format!(
                "  Parse failed: {parse_failed_count} file(s), each named with its outcome"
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
    std::mem::forget((resolution, extractions, analysis));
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

fn lsp_skipped_language_json(
    skipped: &devmap_resolve::lsp::LspSkippedLanguage,
) -> serde_json::Value {
    serde_json::json!({
        "language": skipped.language,
        "files": skipped.files,
        "sites": skipped.sites,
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

/// One `parse_failed_files` entry. The outcome is always `"failed"`: partial,
/// fallback, and skipped parses are not in the list.
fn parse_failed_row(path: &str, reason: &str) -> serde_json::Value {
    serde_json::json!({
        "path": path,
        "outcome": "failed",
        "reason": reason,
    })
}

/// The same list for a build that holds only part of the tree, read from the
/// rows generation `generation` stored for every file of it.
fn stored_parse_failed_json(store: &Store, generation: u32) -> anyhow::Result<serde_json::Value> {
    let label = devmap_analyze::ExtractionGap::ParseFailed.label();
    // Unbounded: the list is complete or the build says why it is not.
    let (rows, _) = store
        .coverage_gap_rows_in(generation, &[label], usize::MAX)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "generation {generation} is gone from the store; its parse failures cannot be listed"
            )
        })?;
    Ok(rows
        .iter()
        .map(|(_, path, reason)| parse_failed_row(path, reason))
        .collect())
}

/// The top-level `parse_budget` key of a build's JSON result: the counts of
/// `file_progress.extraction.budget_retry`, unchanged.
/// One object per extraction that [`devmap_extract::Extraction::is_parse_failure`]
/// counts, in extraction order.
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
            Some(parse_failed_row(&ext.file_path, reason))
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

/// Place the identities this build hashed under beside the store it committed to.
/// Called with the writer lock held, after the commit. Losing it costs the next
/// walk a full hash and nothing else, so a failure is said and the build stands.
fn write_source_identities(
    progress: &ProgressReporter,
    record: devmap_store::source_identities::SourceIdentitiesRecord,
    generation: u32,
) {
    let (path, bytes) = record.for_generation(generation);
    if let Err(error) = devmap_query::write_atomic(&path, &bytes) {
        progress.display.diagnostic(format_args!(
            "source identities: {} was not written, so the next freshness check reads every file: {error}",
            path.display()
        ));
    }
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

/// Reclaim free pages, and take out what an earlier extractor stored once the
/// files that were exported from it are written again.
fn vacuum(
    store: &Store,
    root: &std::path::Path,
    progress: &crate::reporter::ProgressReporter,
) -> anyhow::Result<devmap_store::VacuumOutcome> {
    Ok(store.vacuum_if_needed_after(&mut || {
        let unrenewed = devmap_query::renew_exports(store, root)
            .map_err(|error| format!("an exported file could not be written again: {error:#}"))?;
        if let Some(note) = unrenewed.note() {
            progress.display.diagnostic(format_args!("{note}"));
        }
        Ok(())
    })?)
}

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
        use devmap_store::reuse_cache::{
            bind_reuse_cache, check_reuse_binding, reuse_binding_path,
        };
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
}
