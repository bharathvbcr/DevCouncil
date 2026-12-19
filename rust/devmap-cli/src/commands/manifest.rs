use std::path::{Path, PathBuf};

use devmap_query::freshness::InventoryLimits;
use devmap_query::{
    ArtifactHooks, ConsumerArtifactOutcome, ConsumerArtifactRequest, GuideRefreshMode,
};
use devmap_store::Store;

use crate::cli::{default_root_hint, root_parser, Cli, InventoryFlags, StampFlags};
use crate::diagnostic;
use crate::output::{emit_json, open_for_read};
use crate::reporter::ProgressReporter;

#[derive(clap::Args)]
#[group(id = "Manifest")]
pub(crate) struct Args {
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
    /// Unset, resolved against `path`'s state directory. See
    /// `devmap_extract::paths`.
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,
    /// Symbol-level graph companion artifact. Unset, resolved against
    /// `path`'s state directory.
    #[arg(long)]
    pub(crate) graph_output: Option<PathBuf>,
    /// Also write the interned encoding of the same graph here.
    ///
    /// Opt-in and additive: the verbose artifact above stays canonical and
    /// is written either way, because every existing consumer reads it.
    /// This form carries the identical model with each distinct string
    /// written once and referred to by index — on this repository
    /// 20,899,318 B becomes 4,951,872 B (-76.3%), `json.loads` 103.2 ms
    /// becomes 49.5 ms, write+fsync 10.7 ms becomes 4.2 ms. `source` and
    /// `target` alone were 52.6% of the verbose file: 14,324 distinct
    /// endpoint strings written 147,726 times.
    ///
    /// It does **not** make the graph readable by an agent — 5.2M tokens
    /// becomes 1.2M, which is still unopenable. It buys bytes, parse time
    /// and disk churn. Use `devmap search` / `impact` / `trace` to read the
    /// graph.
    #[arg(long)]
    pub(crate) compact_graph_output: Option<PathBuf>,
    /// Also write the marker-guarded agent guides, `AGENTS.md` and
    /// `CLAUDE.md`.
    ///
    /// Opt-in: creating two files in somebody's repository is not a thing a
    /// code index should do unasked. A guide carrying the `Managed by devmap`
    /// marker is rewritten whole; one carrying a `devmap:begin` / `devmap:end`
    /// line pair has only the lines between them rewritten, every byte
    /// outside kept; a guide with neither is hand-written and is never
    /// touched unless `--adopt-guides` is given.
    #[arg(long)]
    pub(crate) guides: bool,
    /// With `--guides`: append a DevMap block to a hand-written `AGENTS.md` /
    /// `CLAUDE.md`, keeping its existing text byte for byte. Later runs
    /// refresh only the block and need no flag.
    #[arg(long, requires = "guides")]
    pub(crate) adopt_guides: bool,
    /// Write `repo_map.json` only and skip serializing/writing `code_graph.json`.
    ///
    /// Preserves any existing `code_graph.json` record (with its original
    /// generation) in the artifact sidecar so `devmap status` accurately
    /// reports `repo_map` as current and `code_graph` as lagging without
    /// paying to rewrite a multi-tens-of-MB code graph on routine refreshes.
    #[arg(long, conflicts_with_all = ["graph_output", "compact_graph_output"])]
    pub(crate) repo_map_only: bool,
    /// Replace a Python-schema or otherwise foreign repo map / code graph.
    #[arg(long, default_value_t = false)]
    pub(crate) force: bool,
    #[command(flatten)]
    pub(crate) stamps: StampFlags,
    #[command(flatten)]
    pub(crate) inventory: InventoryFlags,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        path: _,
        output,
        graph_output,
        compact_graph_output,
        guides,
        adopt_guides,
        repo_map_only,
        force,
        stamps,
        inventory,
    } = args;
    let path = &cli.root_hint();
    let store = open_for_read(cli)?.require_plain()?;
    let outcome = write_consumer_artifacts(
        &store,
        ManifestRequest {
            progress: None,
            path,
            db: &cli.db(),
            output: &resolve_map_output(output, path),
            graph_output: &resolve_graph_output(graph_output, path),
            compact_graph_output: compact_graph_output.as_deref(),
            include_code_graph: !*repo_map_only,
            force: *force,
            stamps,
            inventory: (*inventory).into(),
            guides: guide_request(*guides, *adopt_guides),
        },
    )?;
    report_manifest(cli, &outcome)?;
    Ok(())
}

/// The guide request `--guides` / `--adopt-guides` make.
pub(crate) fn guide_request(
    guides: bool,
    adopt_guides: bool,
) -> Option<devmap_query::guides::HandWrittenGuides> {
    guides.then_some(if adopt_guides {
        devmap_query::guides::HandWrittenGuides::Adopt
    } else {
        devmap_query::guides::HandWrittenGuides::Preserve
    })
}

/// Everything one `manifest` write needs, whether it was asked for on its own
/// or fused onto the end of a build.
pub(crate) struct ManifestRequest<'a> {
    pub(crate) progress: Option<&'a ProgressReporter>,
    /// The tree the caller named. Used only when the store cannot say where its
    /// repository root is.
    pub(crate) path: &'a std::path::Path,
    pub(crate) db: &'a std::path::Path,
    pub(crate) output: &'a std::path::Path,
    pub(crate) graph_output: &'a std::path::Path,
    pub(crate) compact_graph_output: Option<&'a std::path::Path>,
    /// When `false` (`--repo-map` / `--repo-map-only`), emit `repo_map.json`
    /// only and skip generating or rewriting `code_graph.json`.
    pub(crate) include_code_graph: bool,
    pub(crate) force: bool,
    pub(crate) stamps: &'a StampFlags,
    pub(crate) inventory: InventoryLimits,
    /// Write the marker-guarded agent guides from this generation, and what to
    /// do with a hand-written one. `None`: guides were not asked for.
    pub(crate) guides: Option<devmap_query::guides::HandWrittenGuides>,
}

/// What a `manifest` write did, for the caller's `--json` payload.
pub(crate) type ManifestOutcome = ConsumerArtifactOutcome;

struct CliArtifactHooks<'a> {
    progress: Option<&'a ProgressReporter>,
}

impl ArtifactHooks for CliArtifactHooks<'_> {
    fn run_phase(
        &mut self,
        label: &str,
        work: &mut dyn FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        match self.progress {
            Some(progress) => progress.timed(label, work),
            None => work(),
        }
    }

    fn diagnostic(&mut self, message: String) {
        if let Some(progress) = self.progress {
            progress.display.diagnostic(message);
        } else {
            diagnostic(format_args!("{message}"));
        }
    }
}

pub(crate) fn write_consumer_artifacts(
    store: &Store,
    request: ManifestRequest<'_>,
) -> anyhow::Result<ManifestOutcome> {
    let mut hooks = CliArtifactHooks {
        progress: request.progress,
    };
    let guides = match request.guides {
        Some(hand_written) => GuideRefreshMode::Explicit(hand_written),
        None => GuideRefreshMode::None,
    };
    devmap_query::write_consumer_artifacts(
        store,
        ConsumerArtifactRequest {
            path: request.path,
            db: request.db,
            output: request.output,
            graph_output: request.graph_output,
            compact_graph_output: request.compact_graph_output,
            include_code_graph: request.include_code_graph,
            force: request.force,
            supplied_stamps: request.stamps.supplied(),
            inventory: request.inventory,
            guides,
            cancel: None,
            build_cancel: None,
        },
        &mut hooks,
    )
}

/// The `manifest` result, as JSON or as the two human lines it always printed.
pub(crate) fn report_manifest(cli: &Cli, outcome: &ManifestOutcome) -> anyhow::Result<()> {
    if cli.json {
        return emit_json(cli, &manifest_json(outcome));
    }
    if outcome.artifacts_unchanged {
        if let Some(graph_output) = &outcome.graph_output {
            outln!(
                "Artifacts already current for generation #{} ({:?}, {:?}).",
                outcome.generation_id,
                outcome.output,
                graph_output
            );
        } else {
            outln!(
                "Repo map already current for generation #{} ({:?}).",
                outcome.generation_id,
                outcome.output,
            );
        }
    } else {
        outln!("Manifest written to {:?}", outcome.output);
        if let Some(graph_output) = &outcome.graph_output {
            outln!("Code graph written to {:?}", graph_output);
        }
        if let Some(destination) = &outcome.compact_graph_output {
            outln!("Interned code graph written to {:?}", destination);
        }
    }
    for guide in &outcome.guides {
        let scope = if guide.block { " (devmap block)" } else { "" };
        let note = match &guide.disposition {
            devmap_query::guides::GuideDisposition::Created => "created".to_string(),
            devmap_query::guides::GuideDisposition::Updated => format!("updated{scope}"),
            devmap_query::guides::GuideDisposition::Unchanged => format!("already current{scope}"),
            devmap_query::guides::GuideDisposition::NotOurs => "left alone (hand-written: no \
                `Managed by devmap` marker and no devmap:begin/devmap:end block; \
                `--adopt-guides` appends a block)"
                .to_string(),
            devmap_query::guides::GuideDisposition::Adopted => {
                "devmap block appended after the hand-written text".to_string()
            }
            devmap_query::guides::GuideDisposition::MalformedBlock(reason) => {
                format!("left alone, NOT refreshed: malformed devmap block ({reason})")
            }
            devmap_query::guides::GuideDisposition::Linked(sibling) => {
                format!("a link to {sibling}, which is handled as itself")
            }
            devmap_query::guides::GuideDisposition::Refused(reason) => {
                format!("left alone, NOT refreshed: could not be read ({reason})")
            }
        };
        outln!("  guide {}: {note}", guide.path.display());
    }
    if !outcome.freshness_unavailable_reason.is_empty() {
        outln!(
            "  freshness stamps unavailable: {}",
            outcome.freshness_unavailable_reason
        );
    }
    Ok(())
}

pub(crate) fn manifest_json(outcome: &ManifestOutcome) -> serde_json::Value {
    serde_json::json!({
        "output": outcome.output,
        "graph_output": outcome.graph_output,
        // Absent, not empty, when no interned artifact was asked for: `""`
        // would read as a path that failed.
        "compact_graph_output": outcome.compact_graph_output,
        "generation_id": outcome.generation_id,
        // The artifacts on disk were already the ones this run would write, so
        // the generation was never read and nothing was serialized. Reported
        // rather than left silent: a caller timing this command needs to know
        // which of the two paths it measured.
        "artifacts_unchanged": outcome.artifacts_unchanged,
        "freshness_source": outcome.freshness_source,
        "freshness_unavailable_reason": outcome.freshness_unavailable_reason,
        // Every file considered, with what happened to it. A guide left alone
        // because it is hand-written is reported as such rather than omitted:
        // "not refreshed" and "not ours to refresh" are different facts, and a
        // caller that cannot tell them apart cannot tell a working install from
        // a guide that silently stopped tracking the map.
        "guides": outcome.guides.iter().map(|guide| serde_json::json!({
            "path": guide.path,
            "disposition": guide.disposition.as_str(),
            "block": guide.block,
            "reason": guide.disposition.reason(),
            "changed": guide.changed(),
            "needs_attention": guide.needs_attention(),
        })).collect::<Vec<_>>(),
    })
}

/// Where `repo_map.json` goes for this invocation.
///
/// An explicit `--output` is used as given. Otherwise the artifact lands in
/// whichever state directory `root` resolves to, so the map is written beside
/// the store that produced it rather than into a directory chosen by the
/// caller's shell.
pub(crate) fn resolve_map_output(explicit: &Option<PathBuf>, root: &Path) -> PathBuf {
    explicit
        .clone()
        .unwrap_or_else(|| devmap_extract::paths::repo_map_path(root))
}

/// Where `code_graph.json` goes for this invocation. See [`resolve_map_output`].
pub(crate) fn resolve_graph_output(explicit: &Option<PathBuf>, root: &Path) -> PathBuf {
    explicit
        .clone()
        .unwrap_or_else(|| devmap_extract::paths::code_graph_path(root))
}
