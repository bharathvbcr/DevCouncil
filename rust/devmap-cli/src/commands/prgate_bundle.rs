//! Composite `devmap prgate-bundle` command.
//!
//! Opens the SQLite store once, pins one generation, and runs all seven PR gate
//! analysis stages (`blast`, `diff-check`, `breaking-check`, `diagnostics`,
//! `preview`, `shape-check`, and batched `access` provenance) with per-stage
//! failure isolation and internal deadlines, emitting one versioned
//! `dc.prgate_bundle/v1` JSON document.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use dc_breaking_check::{BreakingCheckOptions, DEFAULT_MIN_CONFIDENCE, DEFAULT_TRANSITIVE_DEPTH};
use devmap_query::access_report::{
    DEFAULT_ACCESS_BUDGET, DEFAULT_ACCESS_DEPTH, DEFAULT_ACCESS_LIMIT,
};

use crate::cli::Cli;
use crate::commands::access::compute_access;
use crate::commands::routes::{repo_root_for, scan_budget};
use crate::output::{open_for_read, ReadStore};

pub(crate) const PRGATE_BUNDLE_SCHEMA: &str = "dc.prgate_bundle/v1";
pub(crate) const DEFAULT_ACCESS_MAX_SEEDS: usize = 32;
pub(crate) const DEFAULT_ACCESS_TIMEOUT_MS: u64 = 10_000;
pub(crate) const DEFAULT_PREVIEW_TIMEOUT_MS: u64 = 30_000;
pub(crate) const DEFAULT_PREVIEW_MAX_FILE_BYTES: u64 = 1 << 20; // 1 MiB
const DEFAULT_PREVIEW_BUDGET: u32 = 2000;
const DEFAULT_SHAPE_MAX_FILES: usize = 5_000;
const DEFAULT_SHAPE_MAX_FILE_BYTES: u64 = 1 << 20;

#[derive(clap::Args)]
#[group(id = "PrgateBundle")]
pub(crate) struct Args {
    /// Base / merge-base git revision for blast, diff-check, breaking-check, and previews.
    #[arg(long)]
    pub(crate) since: String,
    /// Optional head git revision for breaking-check (defaults to indexed HEAD).
    #[arg(long)]
    pub(crate) head: Option<String>,
    /// Inbound call-graph walk depth for blast.
    #[arg(long, default_value_t = dc_regress::DEFAULT_BLAST_DEPTH)]
    pub(crate) depth: u32,
    /// Repository-relative paths to scope diagnostics (repeatable).
    #[arg(long = "path")]
    pub(crate) paths: Vec<String>,
    /// Repository-relative changed files to consider for preview checks (repeatable).
    /// When omitted, falls back to `blast.changed_files`.
    #[arg(long = "changed-file")]
    pub(crate) changed_files: Vec<String>,
    /// Token budget for the diagnostics stage.
    #[arg(long, default_value_t = devmap_query::Budget::DIAGNOSTICS)]
    pub(crate) diagnostics_budget: u32,
    /// Skip git-log churn computation during diagnostics.
    #[arg(long, default_value_t = false)]
    pub(crate) no_churn: bool,
    /// Optional route filter for shape-check.
    #[arg(long)]
    pub(crate) shape_filter: Option<String>,
    /// Run batched advisory access-provenance checks over sorted blast seeds.
    #[arg(long, default_value_t = false)]
    pub(crate) access_provenance: bool,
    /// Maximum sorted blast seeds checked during access provenance.
    #[arg(long, default_value_t = DEFAULT_ACCESS_MAX_SEEDS)]
    pub(crate) access_max_seeds: usize,
    /// Internal deadline in milliseconds for the batched access-provenance stage.
    #[arg(long, default_value_t = DEFAULT_ACCESS_TIMEOUT_MS)]
    pub(crate) access_timeout_ms: u64,
    /// Internal per-file deadline in milliseconds for preview checks.
    #[arg(long, default_value_t = DEFAULT_PREVIEW_TIMEOUT_MS)]
    pub(crate) preview_timeout_ms: u64,
    /// Maximum bytes read per file for preview checks (capped at 1 MiB).
    #[arg(long, default_value_t = DEFAULT_PREVIEW_MAX_FILE_BYTES)]
    pub(crate) preview_max_file_bytes: u64,
}

struct PreviewBundleItem {
    path: String,
    report: Option<serde_json::Value>,
    error: Option<String>,
    skipped: bool,
}

impl PreviewBundleItem {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "path": self.path,
            "report": self.report,
            "error": self.error,
            "skipped": self.skipped,
        })
    }
}

#[derive(Default)]
struct AccessProvenanceBundleSummary {
    probed: bool,
    available: bool,
    seeds_checked: usize,
    seeds_omitted: usize,
    mutating_seeds: usize,
    readonly_seeds: usize,
    unrecorded_sites: usize,
    truncated_walks: usize,
}

impl AccessProvenanceBundleSummary {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "probed": self.probed,
            "available": self.available,
            "seeds_checked": self.seeds_checked,
            "seeds_omitted": self.seeds_omitted,
            "mutating_seeds": self.mutating_seeds,
            "readonly_seeds": self.readonly_seeds,
            "unrecorded_sites": self.unrecorded_sites,
            "truncated_walks": self.truncated_walks,
        })
    }
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let read_store = open_for_read(cli)?;

    let pinned_generation = match &read_store {
        ReadStore::Plain(store) => store.latest_generation_id()?,
        ReadStore::Stacked(stacked) => stacked.base_store().latest_generation_id()?,
    };

    let repo_root = match &read_store {
        ReadStore::Plain(store) => repo_root_for(store, &cli.root_hint())?,
        ReadStore::Stacked(stacked) => stacked.worktree_root().to_path_buf(),
    };
    let blast_root = match &read_store {
        ReadStore::Plain(_) => {
            std::path::absolute(cli.root_hint()).unwrap_or_else(|_| cli.root_hint().to_path_buf())
        }
        ReadStore::Stacked(stacked) => stacked.worktree_root().to_path_buf(),
    };

    // Stage 1: blast
    let (blast_report, blast_json, blast_error, indexed_head) =
        run_blast_stage(&read_store, &blast_root, &args.since, args.depth);

    // Stage 2: diff-check
    let (diff_check_json, diff_check_error) =
        run_diff_check_stage(&read_store, &repo_root, &args.since);

    // Stage 3: breaking-check
    let breaking_head = args
        .head
        .as_deref()
        .or(indexed_head.as_deref())
        .unwrap_or("HEAD");
    let (breaking_check_json, breaking_check_error) =
        run_breaking_check_stage(&read_store, &repo_root, &args.since, breaking_head);

    // Stage 4: diagnostics
    let (diagnostics_json, diagnostics_error) = run_diagnostics_stage(
        &read_store,
        args.diagnostics_budget,
        &args.paths,
        args.no_churn,
    );

    // Stages 5, 6, 7 run when blast succeeded (mirroring legacy prgate_workflow.go).
    let (previews, previews_error, shape_check_json, shape_check_error, access_json, access_error) =
        if let Some(blast) = blast_report.as_ref() {
            let preview_items = run_previews_stage(
                &read_store,
                &repo_root,
                &args.since,
                &args.changed_files,
                blast,
                args.preview_timeout_ms,
                args.preview_max_file_bytes,
            );
            let (shape_json, shape_err) =
                run_shape_check_stage(&read_store, &repo_root, args.shape_filter.as_deref());
            let (acc_json, acc_err): (Option<serde_json::Value>, Option<String>) =
                if args.access_provenance {
                    let summary = run_access_stage(
                        &read_store,
                        &repo_root,
                        &blast.seeds,
                        args.access_max_seeds,
                        args.access_timeout_ms,
                    );
                    (Some(summary.to_json()), None)
                } else {
                    (None, None)
                };
            (
                Some(preview_items),
                None::<String>,
                shape_json,
                shape_err,
                acc_json,
                acc_err,
            )
        } else {
            (None, None, None, None, None, None)
        };

    // Verify single-generation snapshot consistency across the entire bundle.
    let final_generation = match &read_store {
        ReadStore::Plain(store) => store.latest_generation_id()?,
        ReadStore::Stacked(stacked) => stacked.base_store().latest_generation_id()?,
    };
    if final_generation != pinned_generation {
        anyhow::bail!(
            "devmap store generation drifted during prgate-bundle (started={pinned_generation:?}, finished={final_generation:?})"
        );
    }

    let previews_json: Option<Vec<serde_json::Value>> =
        previews.map(|items| items.iter().map(PreviewBundleItem::to_json).collect());

    let payload = serde_json::json!({
        "schema": PRGATE_BUNDLE_SCHEMA,
        "generation_id": pinned_generation,
        "indexed_head": indexed_head,
        "blast": blast_json,
        "blast_error": blast_error,
        "diff_check": diff_check_json,
        "diff_check_error": diff_check_error,
        "breaking_check": breaking_check_json,
        "breaking_check_error": breaking_check_error,
        "diagnostics": diagnostics_json,
        "diagnostics_error": diagnostics_error,
        "previews": previews_json,
        "previews_error": previews_error,
        "shape_check": shape_check_json,
        "shape_check_error": shape_check_error,
        "access_provenance": access_json,
        "access_provenance_error": access_error,
    });

    if cli.json {
        read_store.emit_answer(cli, payload)?;
    } else {
        outln!(
            "prgate-bundle ({PRGATE_BUNDLE_SCHEMA}, generation={:?}): blast={} diff-check={} breaking-check={} diagnostics={} previews={} shape-check={} access={}",
            pinned_generation,
            if blast_error.is_none() { "ok" } else { "err" },
            if diff_check_error.is_none() { "ok" } else { "err" },
            if breaking_check_error.is_none() { "ok" } else { "err" },
            if diagnostics_error.is_none() { "ok" } else { "err" },
            previews_json.as_ref().map_or(0, Vec::len),
            if shape_check_error.is_none() { "ok" } else { "err" },
            if args.access_provenance { "ok" } else { "skipped" },
        );
        read_store.warn_incomplete()?;
    }
    Ok(())
}

fn run_blast_stage(
    read_store: &ReadStore,
    root: &Path,
    since: &str,
    depth: u32,
) -> (
    Option<dc_regress::BlastReport>,
    Option<serde_json::Value>,
    Option<String>,
    Option<String>,
) {
    let graph_res = match read_store {
        ReadStore::Plain(store) => dc_regress_store::StoreGraph::new(store, root),
        ReadStore::Stacked(stacked) => dc_regress_store::StoreGraph::from_stacked(stacked),
    };
    let graph = match graph_res {
        Ok(g) => g,
        Err(err) => return (None, None, Some(err.to_string()), None),
    };
    let until = match graph.indexed_head().map(str::to_string) {
        Some(head) => head,
        None => {
            return (
                None,
                None,
                Some(
                    "this store recorded no head commit, so there is no revision whose \
                     content its spans are known to describe — run `devmap build` in a \
                     git repository first"
                        .to_string(),
                ),
                None,
            );
        }
    };
    let report = dc_regress::blast(root, &graph, since, &until, depth);
    match serde_json::to_value(&report) {
        Ok(val) => (Some(report), Some(val), None, Some(until)),
        Err(err) => (None, None, Some(err.to_string()), Some(until)),
    }
}

fn run_diff_check_stage(
    read_store: &ReadStore,
    root: &Path,
    since: &str,
) -> (Option<serde_json::Value>, Option<String>) {
    let options = devmap_query::DiffCheckOptions::default();
    let cache_store = open_breaking_cache_store(read_store, root);
    let result = match read_store {
        ReadStore::Plain(store) => dc_breaking_check::diff_check_store_with_cache(
            store,
            cache_store.as_ref(),
            root,
            since,
            &options,
        ),
        ReadStore::Stacked(stacked) => dc_breaking_check::diff_check_stacked_with_cache(
            stacked,
            cache_store.as_ref(),
            root,
            since,
            &options,
        ),
    };
    match result {
        Ok(report) => match serde_json::to_value(&report) {
            Ok(val) => (Some(val), None),
            Err(err) => (None, Some(err.to_string())),
        },
        Err(err) => (None, Some(err.to_string())),
    }
}

/// Open a durable writable breaking-check cache store for `read_store`.
///
/// - For `ReadStore::Stacked`, or for `ReadStore::Plain` inside a linked git
///   worktree (e.g. an ephemeral PR-gate worktree attached to a warm bare mirror),
///   opens `<common_git_dir>/devmap/breaking-cache.sqlite` so consecutive
///   ephemeral worktrees attached to the same repository mirror share
///   `breaking_file_decl_cache` and `breaking_range_verdict_cache` without
///   mutating immutable `0444` base snapshots or losing cached verdicts when
///   ephemeral worktrees are cleaned up.
/// - For `ReadStore::Plain` in a standalone checkout, opens `store.path()`
///   read-write when writable.
///
/// Fails open to `None` (read-only cache lookup) if the directory or SQLite
/// file is unwritable or schema-incompatible.
pub(crate) fn open_breaking_cache_store(
    read_store: &ReadStore,
    root: &Path,
) -> Option<devmap_store::Store> {
    let open_shared = |worktree_root: &Path| -> Option<devmap_store::Store> {
        let common = devmap_extract::paths::registered_common_git_dir(worktree_root)?;
        let cache_dir = common.join("devmap");
        std::fs::create_dir_all(&cache_dir).ok()?;
        let cache_path = cache_dir.join("breaking-cache.sqlite");
        let cache = devmap_store::Store::open(&cache_path).ok()?;
        // No build ever visits this file, and a row of an older extractor stays
        // in it unread: the clean-up empties it when more text is withheld.
        if cache.may_hold_older_text().ok()? && cache.take_out_older_text().ok()?.is_some() {
            return None;
        }
        Some(cache)
    };
    match read_store {
        ReadStore::Plain(store) => {
            if root.join(".git").is_file() {
                if let Some(shared) = open_shared(root) {
                    return Some(shared);
                }
            }
            store.path().and_then(|p| devmap_store::Store::open(p).ok())
        }
        ReadStore::Stacked(stacked) => open_shared(stacked.worktree_root()),
    }
}

fn run_breaking_check_stage(
    read_store: &ReadStore,
    root: &Path,
    base: &str,
    head: &str,
) -> (Option<serde_json::Value>, Option<String>) {
    let opts = BreakingCheckOptions {
        min_confidence: DEFAULT_MIN_CONFIDENCE,
        max_transitive_depth: DEFAULT_TRANSITIVE_DEPTH,
        use_cache: true,
        include_routes: true,
        expected_schema_version: devmap_store::CURRENT_SCHEMA_VERSION,
    };
    let cache_store = open_breaking_cache_store(read_store, root);
    let report = match read_store {
        ReadStore::Plain(store) => dc_breaking_check::check_range_with_cache(
            root,
            store,
            cache_store.as_ref(),
            base,
            head,
            &opts,
        ),
        ReadStore::Stacked(stacked) => dc_breaking_check::check_range_stacked_with_cache(
            root,
            stacked,
            cache_store.as_ref(),
            base,
            head,
            &opts,
        ),
    };
    match serde_json::to_value(&report) {
        Ok(val) => (Some(val), None),
        Err(err) => (None, Some(err.to_string())),
    }
}

fn run_diagnostics_stage(
    read_store: &ReadStore,
    budget: u32,
    paths: &[String],
    no_churn: bool,
) -> (Option<serde_json::Value>, Option<String>) {
    let options = devmap_query::DiagnosticsOptions {
        paths,
        include_churn: !no_churn,
        since: None,
        delta: false,
        languages: &[],
        kinds: &[],
        min_confidence: 0.0,
        clone_kind: None,
        min_nodes: 0,
        include_tests: false,
        cross_file_only: false,
        min_similarity: devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY,
        granularity: devmap_analyze::CloneGranularity::Symbols,
    };
    match read_store
        .engine()
        .diagnostics_with_options(budget, &options)
    {
        Ok(report) => match serde_json::to_value(&report) {
            Ok(val) => (Some(val), None),
            Err(err) => (None, Some(err.to_string())),
        },
        Err(err) => (None, Some(err.to_string())),
    }
}

fn run_shape_check_stage(
    read_store: &ReadStore,
    root: &Path,
    filter: Option<&str>,
) -> (Option<serde_json::Value>, Option<String>) {
    let budget = scan_budget(DEFAULT_SHAPE_MAX_FILES, DEFAULT_SHAPE_MAX_FILE_BYTES);
    let result = match read_store {
        ReadStore::Plain(store) => {
            devmap_query::api_routes::shape_check_from_store(root, store, &budget, filter)
        }
        ReadStore::Stacked(stacked) => devmap_query::graph_core_for_stacked(stacked)
            .map(|graph| devmap_query::api_routes::shape_check(root, &graph, &budget, filter)),
    };
    match result {
        Ok(val) => (Some(val), None),
        Err(err) => (None, Some(err.to_string())),
    }
}

fn run_previews_stage(
    read_store: &ReadStore,
    root: &Path,
    merge_base: &str,
    changed_files: &[String],
    blast: &dc_regress::BlastReport,
    per_file_timeout_ms: u64,
    max_file_bytes: u64,
) -> Vec<PreviewBundleItem> {
    let mut status_by_path: HashMap<&str, &dc_regress::ChangeStatus> = HashMap::new();
    for f in &blast.changed_files {
        status_by_path.insert(f.path.as_str(), &f.status);
    }

    let candidates: Vec<&str> = if !changed_files.is_empty() {
        changed_files.iter().map(String::as_str).collect()
    } else {
        blast
            .changed_files
            .iter()
            .map(|f| f.path.as_str())
            .collect()
    };

    let mut seen: HashSet<&str> = HashSet::with_capacity(candidates.len());
    let mut targets: Vec<&str> = Vec::new();
    for p in candidates {
        if p.is_empty() || !seen.insert(p) {
            continue;
        }
        if matches!(
            status_by_path.get(p),
            Some(dc_regress::ChangeStatus::Added | dc_regress::ChangeStatus::Binary)
        ) {
            continue;
        }
        if !is_prgate_preview_source_path(p) {
            continue;
        }
        targets.push(p);
    }

    if targets.is_empty() {
        return Vec::new();
    }

    let engine = read_store.engine();
    let max_bytes = max_file_bytes.min(devmap_extract::MAX_SOURCE_BYTES);
    let mut out = Vec::with_capacity(targets.len());

    for p in targets {
        if per_file_timeout_ms == 0 {
            out.push(PreviewBundleItem {
                path: p.to_string(),
                report: None,
                error: None,
                skipped: true,
            });
            continue;
        }
        let deadline = Instant::now() + Duration::from_millis(per_file_timeout_ms);
        let spec = format!("{merge_base}:{p}");

        // Check whether the file existed at merge_base; newly added files have
        // no prior symbols to remove or break. `ls-tree` lists nothing for an
        // absent path and fails for an unreadable one; `cat-file` fails for both.
        let list = [
            "--literal-pathspecs",
            "ls-tree",
            "--full-tree",
            "-z",
            merge_base,
            "--",
            p,
        ];
        match run_git_bounded(root, &list, deadline, 64 * 1024) {
            GitOutcome::TimedOut => {
                out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: None,
                    error: None,
                    skipped: true,
                });
                continue;
            }
            GitOutcome::Failed(err) => {
                out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: None,
                    error: Some(err),
                    skipped: false,
                });
                continue;
            }
            GitOutcome::Ok(entry) if entry.is_empty() || entry.starts_with(b"160000 ") => {
                continue;
            }
            GitOutcome::Ok(_) => {}
        }

        let base_bytes = match run_git_bounded(root, &["show", &spec], deadline, max_bytes) {
            GitOutcome::TimedOut => {
                out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: None,
                    error: None,
                    skipped: true,
                });
                continue;
            }
            GitOutcome::Failed(err) => {
                out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: None,
                    error: Some(err),
                    skipped: false,
                });
                continue;
            }
            GitOutcome::Ok(bytes) => bytes,
        };

        if Instant::now() >= deadline {
            out.push(PreviewBundleItem {
                path: p.to_string(),
                report: None,
                error: None,
                skipped: true,
            });
            continue;
        }

        let source = match String::from_utf8(base_bytes) {
            Ok(s) => s,
            Err(err) => {
                out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: None,
                    error: Some(format!("preview base content is not valid UTF-8: {err}")),
                    skipped: false,
                });
                continue;
            }
        };

        match engine.preview(
            p,
            &source,
            DEFAULT_PREVIEW_BUDGET,
            devmap_query::PREVIEW_CALLER_MIN_CONFIDENCE,
        ) {
            Ok(report) => match serde_json::to_value(&report) {
                Ok(val) => out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: Some(val),
                    error: None,
                    skipped: false,
                }),
                Err(err) => out.push(PreviewBundleItem {
                    path: p.to_string(),
                    report: None,
                    error: Some(err.to_string()),
                    skipped: false,
                }),
            },
            Err(err) => out.push(PreviewBundleItem {
                path: p.to_string(),
                report: None,
                error: Some(err.to_string()),
                skipped: false,
            }),
        }
    }

    out
}

enum GitOutcome {
    Ok(Vec<u8>),
    Failed(String),
    TimedOut,
}

fn run_git_bounded(root: &Path, args: &[&str], deadline: Instant, max_bytes: u64) -> GitOutcome {
    if Instant::now() >= deadline {
        return GitOutcome::TimedOut;
    }
    let mut child = match Command::new("git")
        .current_dir(root)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(err) => return GitOutcome::Failed(format!("spawn git: {err}")),
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_handle = std::thread::spawn(move || -> Result<Vec<u8>, String> {
        let Some(pipe) = stdout_pipe else {
            return Ok(Vec::new());
        };
        let mut buf = Vec::new();
        let cap = max_bytes.saturating_add(1);
        pipe.take(cap)
            .read_to_end(&mut buf)
            .map_err(|e| format!("read git stdout: {e}"))?;
        if buf.len() as u64 > max_bytes {
            return Err(format!("git output exceeded {max_bytes} byte limit"));
        }
        Ok(buf)
    });

    let stderr_handle = std::thread::spawn(move || -> Vec<u8> {
        let Some(pipe) = stderr_pipe else {
            return Vec::new();
        };
        let mut buf = Vec::new();
        let _ = pipe.take(4096).read_to_end(&mut buf);
        buf
    });

    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Ok(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break Err(GitOutcome::TimedOut);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                break Err(GitOutcome::Failed(format!("wait git: {err}")));
            }
        }
    };

    let status = match status {
        Ok(st) => st,
        Err(outcome) => {
            let _ = stdout_handle.join();
            let _ = stderr_handle.join();
            return outcome;
        }
    };

    let stdout_res = stdout_handle
        .join()
        .unwrap_or_else(|_| Err("git stdout reader panicked".to_string()));
    let stderr_bytes = stderr_handle.join().unwrap_or_default();

    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
        let code = status.code().unwrap_or(-1);
        if detail.is_empty() {
            return GitOutcome::Failed(format!("git {} exited {code}", args.join(" ")));
        }
        return GitOutcome::Failed(format!("git {} exited {code}: {detail}", args.join(" ")));
    }

    match stdout_res {
        Ok(bytes) => GitOutcome::Ok(bytes),
        Err(err) => GitOutcome::Failed(err),
    }
}

fn run_access_stage(
    read_store: &ReadStore,
    root: &Path,
    seeds: &[dc_regress::SeedSymbol],
    max_seeds: usize,
    timeout_ms: u64,
) -> AccessProvenanceBundleSummary {
    let mut summary = AccessProvenanceBundleSummary {
        probed: true,
        available: true,
        ..Default::default()
    };

    if seeds.is_empty() {
        return summary;
    }

    let mut ordered: Vec<&dc_regress::SeedSymbol> = seeds.iter().collect();
    ordered.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.end_line.cmp(&b.end_line))
    });

    let effective_max = if max_seeds == 0 {
        DEFAULT_ACCESS_MAX_SEEDS
    } else {
        max_seeds
    };
    if ordered.len() > effective_max {
        summary.seeds_omitted = ordered.len() - effective_max;
        ordered.truncate(effective_max);
        summary.truncated_walks += 1;
    }

    let deadline = Instant::now() + Duration::from_millis(timeout_ms);

    for seed in ordered {
        if timeout_ms == 0 || Instant::now() >= deadline {
            summary.truncated_walks += 1;
            break;
        }
        let Some(sym) = safe_access_symbol(&seed.qualified_name) else {
            summary.truncated_walks += 1;
            continue;
        };
        summary.seeds_checked += 1;

        let report = match compute_access(
            read_store,
            root,
            sym,
            DEFAULT_ACCESS_DEPTH,
            DEFAULT_ACCESS_BUDGET,
            DEFAULT_ACCESS_LIMIT,
        ) {
            Ok(rep) => rep,
            Err(_) => {
                summary.truncated_walks += 1;
                continue;
            }
        };

        let unrecorded = report.unrecorded_sites;
        let truncated = report.truncated
            || report
                .walk_incomplete
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty());
        let mutating =
            report.write_count > 0 || !report.writes.is_empty() || !report.writers.is_empty();

        if unrecorded > 0 {
            summary.unrecorded_sites += unrecorded;
        }
        if truncated {
            summary.truncated_walks += 1;
        }
        if mutating {
            summary.mutating_seeds += 1;
        } else if unrecorded == 0 && !truncated {
            // Strict invariant: never collapse unrecorded access sites or
            // truncated walks into read-only counts.
            summary.readonly_seeds += 1;
        }
    }

    summary
}

fn safe_access_symbol(sym: &str) -> Option<&str> {
    let trimmed = sym.trim();
    if trimmed.is_empty() || trimmed.contains('\0') || trimmed.starts_with('-') {
        return None;
    }
    Some(trimmed)
}

/// Exact mirror of `isPRGatePreviewSourcePath` in
/// `backend/go_orchestrator/cmd/devcouncil/prgate.go`.
pub(crate) fn is_prgate_preview_source_path(p: &str) -> bool {
    let lower = p.to_ascii_lowercase();
    for seg in lower.split('/') {
        if matches!(
            seg,
            "testdata" | "fixtures" | "__fixtures__" | "vendor" | "node_modules"
        ) {
            return false;
        }
    }
    let ext = Path::new(&lower)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    matches!(
        ext,
        "go" | "rs"
            | "ts"
            | "tsx"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "py"
            | "java"
            | "kt"
            | "c"
            | "cc"
            | "cpp"
            | "h"
            | "hpp"
            | "cs"
            | "rb"
            | "php"
            | "swift"
            | "scala"
            | "ex"
            | "exs"
            | "zig"
            | "lua"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_source_path_filter_matches_go_rules() {
        assert!(is_prgate_preview_source_path("src/app.go"));
        assert!(is_prgate_preview_source_path("rust/src/lib.rs"));
        assert!(is_prgate_preview_source_path("web/App.TSX"));
        assert!(!is_prgate_preview_source_path("README.md"));
        assert!(!is_prgate_preview_source_path("testdata/foo.go"));
        assert!(!is_prgate_preview_source_path("pkg/fixtures/bar.py"));
        assert!(!is_prgate_preview_source_path("vendor/mod/baz.go"));
        assert!(!is_prgate_preview_source_path("node_modules/x/index.js"));
    }

    #[test]
    fn safe_access_symbol_rejects_empty_nul_and_dash() {
        assert_eq!(safe_access_symbol("  app.go::Run "), Some("app.go::Run"));
        assert_eq!(safe_access_symbol(""), None);
        assert_eq!(safe_access_symbol("   "), None);
        assert_eq!(safe_access_symbol("-flag"), None);
        assert_eq!(safe_access_symbol("a\0b"), None);
    }
}
