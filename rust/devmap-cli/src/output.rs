//! Output shared by the read commands: the store opener they all use, JSON
//! emission, and the renderers more than one command prints through.

use devmap_query::ResolutionAvailability;
use devmap_store::Store;

use crate::cli::Cli;

/// What a read command opened: the worktree's own store, or a stacked lane
/// (an immutable base plus a delta) that has no store of its own.
pub(crate) enum ReadStore {
    Plain(Box<Store>),
    Stacked(Box<devmap_query::StackedStore>),
}

impl ReadStore {
    /// The query engine over what was opened. A lane answers from its base
    /// merged with its delta.
    pub(crate) fn engine(&self) -> devmap_query::StoreQueryEngine<'_> {
        match self {
            Self::Plain(store) => devmap_query::StoreQueryEngine::new(store),
            Self::Stacked(stacked) => devmap_query::StoreQueryEngine::new(stacked.base_store())
                .with_stacked(Some(stacked)),
        }
    }

    /// Print a JSON answer. A lane's answer also carries what it may be missing
    /// (see [`devmap_query::StackedStore::attach_incompleteness`]), the same
    /// statement the MCP server makes, so the two transports cannot disagree.
    pub(crate) fn emit_answer(
        &self,
        cli: &Cli,
        mut answer: serde_json::Value,
    ) -> anyhow::Result<()> {
        if let Self::Stacked(stacked) = self {
            stacked.attach_incompleteness(&mut answer)?;
        }
        let opened = match self {
            Self::Plain(store) => store,
            Self::Stacked(stacked) => stacked.base_store(),
        };
        emit_store_answer(cli, opened, answer)
    }

    /// After a human-readable answer: the lane's incompleteness warning, if any.
    pub(crate) fn warn_incomplete(&self) -> anyhow::Result<()> {
        if let Self::Stacked(stacked) = self {
            if let Some(reason) = stacked.incompleteness_reason()? {
                outln!("warning: {reason}");
            }
        }
        Ok(())
    }

    /// The store, for a command that reads the whole of it. A lane has none to
    /// give, and answering such a command from its base alone would be silent.
    pub(crate) fn require_plain(self) -> anyhow::Result<Store> {
        match self {
            Self::Plain(store) => Ok(*store),
            Self::Stacked(stacked) => anyhow::bail!(
                "worktree at {} uses a stacked delta store (no standalone devmap.sqlite); \
                 this command reads the whole store, so run `devmap build` first",
                stacked.worktree_root().display()
            ),
        }
    }
}

/// The one opener for read commands. It never writes, never syncs a delta and
/// never upgrades: a worktree with a store gets that store; one with only a
/// stack lease gets the lane; a retired `base_store_ref.json` pointer is refused
/// by name (`StackedStore::open_if_leased` runs `refuse_legacy_base_store_ref`
/// for a lane with neither a store nor a lease).
pub(crate) fn open_for_read(cli: &Cli) -> anyhow::Result<ReadStore> {
    let db = cli.db();
    if !db.is_file() {
        if cli.db.is_none() {
            if let Some(stacked) = devmap_query::StackedStore::open_if_leased(&cli.root_hint())? {
                if !cli.freshness_walk_disabled() {
                    stacked
                        .base_store()
                        .enable_lazy_source_verification_with_budget(
                            cli.cli_freshness_walk_budget(),
                        );
                }
                return Ok(ReadStore::Stacked(Box::new(stacked)));
            }
        }
        anyhow::bail!(
            "no devmap store at {} — run `devmap build` first",
            db.display()
        );
    }
    // Navigation must never perform a compatibility upgrade under live clients.
    // A store whose only fault is its full-text index can still answer graph
    // queries that do not touch FTS; search itself fails with the typed FTS
    // error when queried.
    let store = match Store::open_read_only(&db) {
        Ok(store) => store,
        Err(error) if Store::sqlite_error_is_full_text_damage(&error) => {
            Store::open_read_only_with(
                &db,
                devmap_store::ReaderMemory::CURRENT.tolerating_full_text_damage(),
            )?
        }
        Err(error) => return Err(error.into()),
    };
    if cli.db.is_none() {
        store.validate_repo_root(&cli.root_hint())?;
    }
    if !cli.freshness_walk_disabled() {
        store.enable_lazy_source_verification_with_budget(cli.cli_freshness_walk_budget());
    }
    Ok(ReadStore::Plain(Box::new(store)))
}

pub(crate) fn ensure_parent(path: &std::path::Path) -> anyhow::Result<()> {
    // Refuses a linked ancestor before anything is created: `create_dir_all`
    // follows links, so a build the store was about to refuse still left an
    // empty state directory inside the link's target.
    devmap_extract::safe_fs::preflight_write(path)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Print a JSON answer read from `store`, naming the repository it came from
/// as the MCP envelope does, through the same builder. Additive: an answer that
/// already carries a `repository` key keeps it, and only an object can carry
/// one. The store is the path this command opened, never a second resolution.
/// Every read command that prints a store-backed answer goes through here,
/// including the ones that need the whole store (`require_plain`).
pub(crate) fn emit_store_answer(
    cli: &Cli,
    store: &Store,
    mut answer: serde_json::Value,
) -> anyhow::Result<()> {
    if let (Some(object), Some(path)) = (answer.as_object_mut(), store.path()) {
        object.entry("repository").or_insert_with(|| {
            devmap_serve::repo_scope::RepositoryRef::for_cli_read(
                path,
                &cli.root_hint(),
                cli.root.is_some(),
                cli.db.is_some(),
            )
            .to_json()
        });
    }
    let fitted = emit_json_value(cli, answer)?;
    remember_answer(fitted);
    Ok(())
}

/// Print a JSON answer returned by the resident `devmap serve` daemon,
/// preserving the exact `repository` scope envelope and session-log accounting
/// as [`emit_store_answer`] without opening SQLite in this process.
pub(crate) fn emit_daemon_answer(
    cli: &Cli,
    db_path: &std::path::Path,
    mut answer: serde_json::Value,
) -> anyhow::Result<()> {
    if let Some(object) = answer.as_object_mut() {
        object.entry("repository").or_insert_with(|| {
            devmap_serve::repo_scope::RepositoryRef::for_cli_read(
                db_path,
                &cli.root_hint(),
                cli.root.is_some(),
                cli.db.is_some(),
            )
            .to_json()
        });
    }
    let result = emit_json(cli, &answer);
    remember_answer(answer);
    result
}

/// The last JSON answer `emit_store_answer` printed, kept for the query log's
/// honesty fields (`truncated`, `walk_incomplete`, `empty`). A one-shot
/// command prints at most one.
static ANSWERED: std::sync::Mutex<Option<serde_json::Value>> = std::sync::Mutex::new(None);

fn remember_answer(answer: serde_json::Value) {
    if let Ok(mut slot) = ANSWERED.lock() {
        *slot = Some(answer);
    }
}

pub(crate) fn take_answered() -> Option<serde_json::Value> {
    ANSWERED.lock().ok().and_then(|mut slot| slot.take())
}

fn emit_json_value(cli: &Cli, payload: serde_json::Value) -> anyhow::Result<serde_json::Value> {
    if cli.json {
        if cli.max_json_bytes == 0 {
            anyhow::bail!("--max-json-bytes must be at least 1");
        }
        let fitted = devmap_wire_budget::fit_json(
            Some(cli.command_budget_name()),
            payload,
            cli.max_json_bytes,
        )
        .map_err(anyhow::Error::msg)?;
        outln!("{}", serde_json::to_string(&fitted)?);
        Ok(fitted)
    } else {
        outln!("{}", serde_json::to_string_pretty(&payload)?);
        Ok(payload)
    }
}

pub(crate) fn emit_json(cli: &Cli, payload: &serde_json::Value) -> anyhow::Result<()> {
    let _ = emit_json_value(cli, payload.clone())?;
    Ok(())
}

pub(crate) fn emit_unavailable(reason: &str) {
    outln!("unavailable: {reason}");
}

/// Escape terminal control characters (ANSI/OSC escapes, newlines, etc.) so
/// repository-controlled paths or symbol names cannot inject terminal controls.
fn sanitize_terminal_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

/// Render an optional structured recovery hint in CLI text output.
///
/// `already_printed` avoids echoing `recovery.message` verbatim right after an
/// identical `unavailable:` or `note:` line, while still printing suggestions
/// and the recommended next tool.
fn recovery_lines(
    recovery: &devmap_query::RecoveryHint,
    already_printed: Option<&str>,
) -> Vec<String> {
    let mut lines = Vec::new();
    let duplicated = already_printed.is_some_and(|prior| prior.contains(&recovery.message));
    if !duplicated && !recovery.message.is_empty() {
        lines.push(format!(
            "hint: {}",
            sanitize_terminal_text(&recovery.message)
        ));
    }
    if !recovery.suggestions.is_empty() {
        let escaped: Vec<String> = recovery
            .suggestions
            .iter()
            .map(|s| sanitize_terminal_text(s))
            .collect();
        lines.push(format!("suggestions: {}", escaped.join(", ")));
    }
    if let Some(next_tool) = &recovery.next_tool {
        lines.push(format!("next: {}", sanitize_terminal_text(next_tool)));
    }
    lines
}

pub(crate) fn emit_recovery(
    recovery: Option<&devmap_query::RecoveryHint>,
    already_printed: Option<&str>,
) {
    let Some(recovery) = recovery else {
        return;
    };
    for line in recovery_lines(recovery, already_printed) {
        outln!("{line}");
    }
}

/// Render a `"recovery"` JSON object produced by JSON-value query surfaces
/// (`api_impact`, `cypher`).
pub(crate) fn emit_recovery_json(value: &serde_json::Value) {
    if let Ok(hint) = serde_json::from_value::<devmap_query::RecoveryHint>(value.clone()) {
        emit_recovery(Some(&hint), None);
    }
}

/// The line a truncated result must carry, if any.
///
/// Split from the printing so the *policy* can be asserted directly. Mutation
/// testing replaced the whole emitter with `()` and flipped every comparison
/// in its condition without a failure, because nothing observed stdout — and
/// this line is the only thing telling a caller their result was capped.
/// PHASE1_CONTRACT.md:17 is explicit: never present a capped sample as
/// complete coverage. A silent emitter does exactly that.
///
/// `widen` is the flag text the *caller* knows widens its own answer: most
/// commands are sized by `--budget` alone, `explore` also by `--limit`. A
/// caller with nothing that widens the answer passes `None` and the line says
/// nothing about it, rather than naming a flag that does not help.
fn truncation_line(
    shown: u32,
    hidden: u32,
    total: u32,
    truncated: bool,
    widen: Option<&str>,
) -> Option<String> {
    (truncated || hidden > 0).then(|| {
        let mut line = format!("shown {shown} of {total} ({hidden} hidden)");
        if let Some(flag) = widen {
            line.push_str(&format!("; raise {flag} to show more"));
        }
        line
    })
}

/// The flag text for a command whose answer is sized by `--budget` alone.
pub(crate) const WIDEN_BUDGET: &str = "--budget";

/// `explore` sizes its definitions list by `--limit` (how many to consider)
/// and `--budget` (how many of those fit), so either can be the one that binds.
pub(crate) const WIDEN_LIMIT_OR_BUDGET: &str = "--limit or --budget";

pub(crate) fn emit_truncation(
    shown: u32,
    hidden: u32,
    total: u32,
    truncated: bool,
    widen: Option<&str>,
) {
    if let Some(line) = truncation_line(shown, hidden, total, truncated, widen) {
        outln!("{line}");
    }
}

fn source_freshness_line(freshness: &devmap_query::SourceFreshness) -> Option<String> {
    let reason = freshness
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match freshness.fresh {
        Some(true) => None,
        Some(false) => Some(match reason {
            Some(reason) => {
                format!("warning: index is stale ({reason}); run `devmap build` to refresh")
            }
            None => "warning: index is stale; run `devmap build` to refresh".to_string(),
        }),
        None => Some(match reason {
            Some(reason) => format!("warning: index freshness unverified ({reason})"),
            None => "warning: index freshness unverified".to_string(),
        }),
    }
}

pub(crate) fn emit_source_freshness(freshness: &devmap_query::SourceFreshness) {
    if let Some(line) = source_freshness_line(freshness) {
        outln!("{line}");
    }
}

pub(crate) fn emit_search(resp: &devmap_query::Response<devmap_query::SymbolHit>, verbose: bool) {
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        emit_recovery(resp.recovery.as_ref(), Some(reason));
        return;
    }
    emit_scope(resp.scope.as_ref());
    if resp.items.is_empty() {
        outln!("(no matches)");
    } else {
        for hit in &resp.items {
            outln!(
                "{}:{}-{}  {}  {}",
                hit.file_path,
                hit.span.0,
                hit.span.1,
                hit.kind,
                hit.symbol_name
            );
        }
    }
    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
    emit_honesty_summary(&resp.effective_honesty(), verbose);
    if let Some(note) = &resp.note {
        outln!("note: {note}");
    }
    emit_recovery(resp.recovery.as_ref(), resp.note.as_deref());
    emit_source_freshness(&resp.source_freshness);
}

/// One line naming what a scoped answer was ranked over, so a short list in
/// the human output is attributable to the scope as it is in `--json`.
pub(crate) fn emit_scope(scope: Option<&devmap_query::ScopeReport>) {
    let Some(scope) = scope else {
        return;
    };
    let mut named: Vec<String> = scope.paths.clone();
    named.extend(
        scope
            .languages
            .iter()
            .map(|language| format!("[{language}]")),
    );
    named.extend(scope.kinds.iter().map(|kind| format!("kind:{kind}")));
    outln!(
        "scope: {} ({} of {} files, {} of {} symbols)",
        named.join(" "),
        scope.files,
        scope.corpus_files,
        scope.symbols,
        scope.corpus_symbols
    );
    if scope.related_tests_outside_scope > 0 {
        outln!(
            "scope: {} related test file(s) outside the scope left out",
            scope.related_tests_outside_scope
        );
    }
}

/// One edge as text mode prints it.
fn edge_line(edge: &devmap_resolve::ResolvedEdge) -> String {
    format!(
        "{}  --{:?}-->  {}",
        symbol_id(&edge.source_file, &edge.source_symbol),
        edge.edge_kind,
        symbol_id(&edge.target_file, &edge.target_symbol)
    )
}

/// `<file>::<name>` once. The extractors store a symbol already qualified by
/// its file, so prefixing the file again printed every path twice; a symbol
/// that is a bare name (no file qualifier) still gets its file.
fn symbol_id(file: &str, symbol: &str) -> String {
    match symbol.strip_prefix(file) {
        Some(rest) if rest.starts_with("::") => symbol.to_string(),
        _ => format!("{file}::{symbol}"),
    }
}

/// Characters of a caveat message kept in the compact text form.
const WALK_INCOMPLETE_TEXT_CHARS: usize = 160;

/// Render a structured [`devmap_query::HonestySummary`] into text-mode lines.
///
/// `note:` is reserved strictly for a standalone depth-only stop (no warnings
/// and no other caveats). Whenever any warning caveat is present — including a
/// depth stop paired with a coverage gap — every active caveat is rendered with
/// `warning:` so no caveat is silently dropped or downgraded to `note:`.
pub(crate) fn honesty_lines(summary: &devmap_query::HonestySummary, verbose: bool) -> Vec<String> {
    if summary.is_empty() {
        return Vec::new();
    }
    if let Some(depth) = summary.depth_only() {
        let line = if verbose {
            format!("note: {}", summary.caveats[0].message())
        } else {
            format!("note: stopped at the requested depth {depth}; raise --depth to walk further")
        };
        return vec![line];
    }
    summary
        .caveats
        .iter()
        .map(|caveat| {
            if verbose {
                return format!("warning: {}", caveat.message());
            }
            if let devmap_query::HonestyCaveat::DepthStop { depth, .. } = caveat {
                return format!(
                    "warning: stopped at the requested depth {depth}; raise --depth to walk further"
                );
            }
            let raw = caveat.message();
            let multiline = raw.contains('\n');
            let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let over_len = flat.chars().count() > WALK_INCOMPLETE_TEXT_CHARS;
            if over_len {
                let head: String = flat.chars().take(WALK_INCOMPLETE_TEXT_CHARS).collect();
                format!(
                    "warning: {}… (full detail: --verbose or --json)",
                    head.trim_end()
                )
            } else if multiline {
                format!("warning: {flat} (full detail: --verbose or --json)")
            } else {
                format!("warning: {flat}")
            }
        })
        .collect()
}

/// Print all lines of a [`devmap_query::HonestySummary`].
pub(crate) fn emit_honesty_summary(summary: &devmap_query::HonestySummary, verbose: bool) {
    for line in honesty_lines(summary, verbose) {
        outln!("{line}");
    }
}

/// Print all lines of a [`devmap_query::HonestySummary`] with a sub-section
/// prefix (for example `"related tests"` in `ask --evidence`).
pub(crate) fn emit_honesty_summary_prefixed(
    prefix: &str,
    summary: &devmap_query::HonestySummary,
    verbose: bool,
) {
    for line in honesty_lines(summary, verbose) {
        if let Some(rest) = line.strip_prefix("note: ") {
            outln!("note: {prefix}: {rest}");
        } else if let Some(rest) = line.strip_prefix("warning: ") {
            outln!("warning: {prefix}: {rest}");
        } else {
            outln!("{prefix}: {line}");
        }
    }
}

/// Print a legacy `walk_incomplete` reason through [`emit_honesty_summary`].
pub(crate) fn emit_walk_incomplete(reason: &str, verbose: bool) {
    emit_honesty_summary(
        &devmap_query::HonestySummary::from_legacy_reason(reason),
        verbose,
    );
}

pub(crate) fn emit_edges(
    resp: &devmap_query::Response<devmap_resolve::ResolvedEdge>,
    verbose: bool,
) {
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        emit_recovery(resp.recovery.as_ref(), Some(reason));
        return;
    }
    if resp.items.is_empty() {
        outln!("(no edges)");
    } else {
        for edge in &resp.items {
            outln!("{}", edge_line(edge));
        }
    }
    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
    // What a `--min-rung` floor cost, printed only when it cost something.
    //
    // Without it a narrowed answer is indistinguishable at the terminal from a
    // sparse graph, and the second reading is the one that gets a live symbol
    // deleted. Silent when nothing was filtered, so an unfiltered query reads
    // exactly as it did before the flag existed.
    if let Some(rungs) = &resp.rungs {
        if rungs.filtered_out > 0 {
            outln!(
                "note: --min-rung hid {} of {} edges (deterministic {}, high {}, speculative {})",
                rungs.filtered_out,
                rungs.total(),
                rungs.deterministic,
                rungs.high,
                rungs.speculative
            );
        }
    }
    if let Some(accounting) = &resp.access_accounting {
        outln!(
            "note: --access-mode accounting (read {}, write {}, read_write {}, unrecorded {}, filtered_out {}{})",
            accounting.read,
            accounting.write,
            accounting.read_write,
            accounting.unrecorded,
            accounting.filtered_out,
            if accounting.truncated { ", truncated" } else { "" }
        );
    }
    // Distinct from the truncation line, which describes the token budget. This
    // one says the walk that produced `items` stopped before the graph ran out,
    // so `total` is the size of a partial answer.
    emit_honesty_summary(&resp.effective_honesty(), verbose);
    // Information about a complete answer, not a defect in it: no `warning:`.
    if let Some(note) = &resp.note {
        outln!("note: {note}");
    }
    emit_recovery(resp.recovery.as_ref(), resp.note.as_deref());
    emit_source_freshness(&resp.source_freshness);
}

pub(crate) fn emit_blast_radius(radius: &devmap_query::BlastRadius, verbose: bool) {
    if !radius.unmatched_targets.is_empty() {
        outln!(
            "warning: no indexed traversal start for: {}",
            radius.unmatched_targets.join(", ")
        );
    }
    if let ResolutionAvailability::Unavailable { reason } = &radius.layers.resolution {
        emit_unavailable(reason);
        emit_recovery(radius.layers.recovery.as_ref(), Some(reason));
        return;
    }
    outln!("blast radius: {} impacted", radius.total_impacted);
    for layer in &radius.layers.items {
        let confidence = layer
            .lowest_confidence
            .map(|value| format!("{value:.2}"))
            .unwrap_or_else(|| "-".to_string());
        outln!(
            "  depth {}: {} nodes (lowest confidence {confidence}){}",
            layer.depth,
            layer.node_count,
            if layer.nodes_omitted > 0 {
                format!(", {} not listed", layer.nodes_omitted)
            } else {
                String::new()
            }
        );
        for node in &layer.nodes {
            outln!("    {node}");
        }
    }
    emit_truncation(
        radius.layers.shown,
        radius.layers.hidden,
        radius.layers.total,
        radius.layers.truncated,
        Some(WIDEN_BUDGET),
    );
    emit_honesty_summary(&radius.layers.effective_honesty(), verbose);
}

/// Render suppression summary, disclosed suppressed items, and stale-rule audit
/// findings for diagnostic commands (`dead`, `clones`, `bloat`, `diagnostics`).
///
/// Emits nothing when zero items were suppressed and neither disclosure nor
/// auditing was requested, preserving existing human-readable output verbatim.
pub(crate) fn emit_suppressions(
    suppressed_count: usize,
    suppressed_items: Option<&[devmap_query::SuppressedItem]>,
    stale_suppressions: Option<&[devmap_query::StaleSuppression]>,
) {
    if suppressed_count > 0 || suppressed_items.is_some() {
        outln!("\nsuppressed: {suppressed_count} item(s)");
    }
    if let Some(items) = suppressed_items {
        for item in items {
            let target = match (&item.symbol_name, &item.signature) {
                (Some(sym), _) => format!("{}::{sym}", item.file_path),
                (None, Some(sig)) => format!("{}  {sig}", item.file_path),
                (None, None) => item.file_path.clone(),
            };
            let source_kind = match item.source {
                devmap_query::SuppressionSource::Inline => "inline",
                devmap_query::SuppressionSource::Allowlist => "allowlist",
            };
            let source = match item.source_location.as_deref() {
                Some(loc) => format!("{source_kind} {loc}"),
                None => source_kind.to_string(),
            };
            outln!(
                "  [{}] {target}  ({source}): {}",
                item.kind.as_str(),
                item.reason
            );
        }
    }
    if let Some(stale) = stale_suppressions {
        if stale.is_empty() {
            outln!("\nstale suppressions: none");
        } else {
            outln!("\nstale suppressions: {} rule(s)", stale.len());
            for entry in stale {
                let why = match entry.stale_reason {
                    devmap_query::StaleReason::Expired => "expired",
                    devmap_query::StaleReason::Unmatched => "unmatched",
                };
                let source_kind = match entry.source {
                    devmap_query::SuppressionSource::Inline => "inline",
                    devmap_query::SuppressionSource::Allowlist => "allowlist",
                };
                let source = match entry.source_location.as_deref() {
                    Some(loc) => format!("{source_kind} {loc}"),
                    None => source_kind.to_string(),
                };
                let target = match (&entry.file_path, &entry.symbol, &entry.signature) {
                    (Some(p), Some(s), _) => format!(" {p}::{s}"),
                    (Some(p), None, _) => format!(" {p}"),
                    (None, Some(s), _) => format!(" {s}"),
                    (None, None, Some(sig)) => format!(" {sig}"),
                    (None, None, None) => String::new(),
                };
                let expires = entry
                    .expires
                    .as_deref()
                    .map(|d| format!(" expires={d}"))
                    .unwrap_or_default();
                outln!(
                    "  [{}] ({why}) {source}{target}{expires}: {}",
                    entry.kind.as_str(),
                    entry.reason
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A capped result always says so; a complete one stays quiet.
    ///
    /// Both halves of the condition matter. `truncated` alone covers a budget
    /// stop that happened to hide nothing; `hidden > 0` covers a result the
    /// budget did not flag but which dropped rows anyway. Collapsing them to
    /// `&&` silences the first, and any comparison that never fires silences
    /// both — leaving a partial answer indistinguishable from a full one.
    #[test]
    fn a_capped_result_is_always_reported_as_capped() {
        // Complete: nothing hidden, not flagged.
        assert_eq!(truncation_line(10, 0, 10, false, None), None);

        // Flagged by the budget even though nothing is hidden.
        assert!(
            truncation_line(10, 0, 10, true, None).is_some(),
            "a budget-truncated result must say so even with nothing hidden"
        );

        // Rows dropped without the flag.
        let line = truncation_line(3, 7, 10, false, None)
            .expect("hidden rows must be reported even when not flagged");
        assert!(
            line.contains('3') && line.contains("10") && line.contains('7'),
            "{line}"
        );

        // Both.
        assert!(truncation_line(3, 7, 10, true, None).is_some());
    }

    fn edge(
        source_file: &str,
        source_symbol: &str,
        target_file: &str,
        target_symbol: &str,
    ) -> devmap_resolve::ResolvedEdge {
        devmap_resolve::ResolvedEdge {
            source_file: source_file.into(),
            target_file: target_file.into(),
            source_symbol: source_symbol.into(),
            target_symbol: target_symbol.into(),
            edge_kind: devmap_extract::EdgeKind::Calls,
            confidence: devmap_extract::Confidence(1.0),
            resolution: None,
            evidence: None,
            details: None,
            access_mode: None,
        }
    }

    /// A stored symbol id is already `<file>::<name>`; the edge line must not
    /// prepend the file a second time, on either end.
    #[test]
    fn an_edge_line_prints_a_file_path_once_per_symbol() {
        let line = edge_line(&edge(
            "crates/core/flags/hiargs.rs",
            "crates/core/flags/hiargs.rs::HiArgs.searcher",
            "crates/core/main.rs",
            "crates/core/main.rs::search",
        ));
        assert_eq!(
            line,
            "crates/core/flags/hiargs.rs::HiArgs.searcher  --Calls-->  crates/core/main.rs::search"
        );
        assert_eq!(line.matches("hiargs.rs").count(), 1, "{line}");
        assert_eq!(line.matches("main.rs").count(), 1, "{line}");
    }

    /// An id that is not file-qualified (a bare name from an unresolved or
    /// external endpoint) still gets its file, so nothing loses its location.
    #[test]
    fn an_edge_line_qualifies_a_bare_symbol_with_its_file() {
        let line = edge_line(&edge("a.rs", "run", "b.rs", "b.rs::go"));
        assert_eq!(line, "a.rs::run  --Calls-->  b.rs::go");
    }

    /// The truncation line names the flag its caller says widens the answer.
    #[test]
    fn the_truncation_line_names_the_flag_that_shows_the_rest() {
        let line = truncation_line(80, 159, 239, true, Some(WIDEN_BUDGET)).expect("capped");
        assert!(line.starts_with("shown 80 of 239 (159 hidden)"), "{line}");
        assert!(line.contains("raise --budget to show more"), "{line}");
        assert_eq!(truncation_line(10, 0, 10, false, Some(WIDEN_BUDGET)), None);
    }

    /// `explore` is sized by `--limit` as well as `--budget`: with `--limit 5` the
    /// list stays at five at any budget, so naming `--budget` alone would be
    /// false. A caller that has no flag that widens its answer says nothing.
    #[test]
    fn the_truncation_line_names_each_commands_own_widening_flag() {
        let line = truncation_line(20, 97, 117, true, Some(WIDEN_LIMIT_OR_BUDGET)).expect("capped");
        assert!(line.contains("raise --limit or --budget"), "{line}");
        let bare = truncation_line(20, 97, 117, true, None).expect("capped");
        assert_eq!(bare, "shown 20 of 117 (97 hidden)");
    }

    /// `HonestySummary` renders depth-only stops as `note:` and never
    /// downgrades multi-caveat depth stops or coverage warnings to `note:`.
    #[test]
    fn honesty_summary_renders_depth_only_as_note_and_warnings_without_downgrade() {
        let mut depth_only = devmap_query::HonestySummary::default();
        depth_only.push(devmap_query::HonestyCaveat::DepthStop {
            depth: 3,
            message: "the walk did not complete: stopped at depth 3; the result is a lower bound, \
                      not the full blast radius"
                .into(),
        });
        let lines = honesty_lines(&depth_only, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            "note: stopped at the requested depth 3; raise --depth to walk further"
        );

        let mut depth_plus_gap = depth_only.clone();
        depth_plus_gap.push_coverage_gap(
            devmap_query::HonestyCategory::ParseFailure,
            Some(1),
            "the analysis is partial: call extraction did not cover the whole corpus:\n1 file(s) failed to parse,\n6 recovered by pattern",
        );
        let lines = honesty_lines(&depth_plus_gap, false);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines.iter().all(|line| line.starts_with("warning:")),
            "multi-caveat depth stop must not downgrade to note: {lines:?}"
        );
        assert!(
            lines[0].contains("stopped at the requested depth 3"),
            "{lines:?}"
        );
        assert!(lines[1].contains("1 file(s) failed to parse"), "{lines:?}");
        assert!(!lines[1].contains('\n'), "{lines:?}");
        assert!(
            lines[1].contains("--verbose") && lines[1].contains("--json"),
            "{lines:?}"
        );

        let mut capped = devmap_query::HonestySummary::default();
        capped.push(devmap_query::HonestyCaveat::WalkCap {
            category: devmap_query::HonestyCategory::NodeLimit,
            count: Some(500),
            message: "the walk did not complete: stopped at 500 nodes".into(),
        });
        let lines = honesty_lines(&capped, false);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("warning:"), "{lines:?}");
    }

    /// `--verbose` keeps every caveat's full message, including line breaks.
    #[test]
    fn a_verbose_honesty_summary_prints_the_whole_message() {
        let reason = "first clause; second clause;\nthird clause";
        let summary = devmap_query::HonestySummary::from_legacy_reason(reason);
        assert_eq!(
            honesty_lines(&summary, true),
            vec![format!("warning: {reason}")]
        );
        assert_ne!(
            honesty_lines(&summary, false),
            honesty_lines(&summary, true)
        );
    }

    /// A search coverage caveat formats as a single-line warning in default
    /// mode and preserves the full text under `--verbose`.
    #[test]
    fn a_search_walk_incomplete_reason_formats_compact_and_verbose() {
        let reason = "the corpus behind this answer is not a complete read of the repository, \
                      so a name that matches nothing here may still be declared in a file that \
                      was never indexed: the analysis is partial: 1 file(s) partially parsed \
                      (ERROR/MISSING in syntax tree); 2 file(s) failed to parse";
        let summary = devmap_query::HonestySummary::from_legacy_reason(reason);
        let compact_lines = honesty_lines(&summary, false);
        assert_eq!(compact_lines.len(), 1, "{compact_lines:?}");
        let compact = &compact_lines[0];
        assert!(compact.starts_with("warning: "), "{compact}");
        assert!(!compact.contains('\n'), "{compact:?}");
        // Rendered through `honesty_lines` (#173): one clipped caveat line
        // rather than a `+N more caveats` count of `;`-split clauses.
        assert!(compact.contains('…'), "{compact}");
        assert!(
            compact.contains("--verbose") && compact.contains("--json"),
            "{compact}"
        );
        let full = honesty_lines(&summary, true);
        assert_eq!(full, vec![format!("warning: {reason}")]);
    }

    /// `ensure_parent` actually creates the directory it promises.
    ///
    /// It was replaceable with `Ok(())`, which defers the failure to whatever
    /// tries to write the file — reporting a path error instead of a missing
    /// directory.
    #[test]
    fn ensure_parent_creates_the_directory() {
        let dir = std::env::temp_dir().join(format!(
            "devmap-ensure-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let target = dir.join("nested/deeper/out.json");
        assert!(!dir.exists());
        ensure_parent(&target).unwrap();
        assert!(
            target.parent().unwrap().is_dir(),
            "ensure_parent must create the full parent chain"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_freshness_line_warns_only_when_stale_or_unverified() {
        let fresh = devmap_query::SourceFreshness::verified(true, 1);
        assert_eq!(source_freshness_line(&fresh), None);

        let stale =
            devmap_query::SourceFreshness::verified_with_reason(false, 1, "2 files changed");
        let stale_line = source_freshness_line(&stale).expect("stale warns");
        assert!(
            stale_line.starts_with("warning: index is stale"),
            "{stale_line}"
        );
        assert!(stale_line.contains("2 files changed"), "{stale_line}");

        let unverified = devmap_query::SourceFreshness::unverified("walk disabled");
        let unverified_line = source_freshness_line(&unverified).expect("unverified warns");
        assert!(
            unverified_line.starts_with("warning: index freshness unverified"),
            "{unverified_line}"
        );
        assert!(
            unverified_line.contains("walk disabled"),
            "{unverified_line}"
        );
    }

    #[test]
    fn recovery_lines_renders_hint_suggestions_and_next_tool_without_duplicating_prior_text() {
        let hint = devmap_query::RecoveryHint {
            kind: devmap_query::RecoveryKind::SymbolNotFound,
            message: "'foo' was not found in the index.".into(),
            suggestions: vec!["src/a.rs::foo_bar".into()],
            next_tool: Some("devmap_search".into()),
        };
        let full = recovery_lines(&hint, None);
        assert_eq!(
            full,
            vec![
                "hint: 'foo' was not found in the index.",
                "suggestions: src/a.rs::foo_bar",
                "next: devmap_search",
            ]
        );
        let deduped = recovery_lines(&hint, Some("'foo' was not found in the index."));
        assert_eq!(
            deduped,
            vec!["suggestions: src/a.rs::foo_bar", "next: devmap_search"]
        );

        let untrusted = devmap_query::RecoveryHint {
            kind: devmap_query::RecoveryKind::FileNotInIndex,
            message: "bad\x1b[31mmsg\nline".into(),
            suggestions: vec!["src/\x1b]0;title\x07file.rs".into()],
            next_tool: Some("devmap_search".into()),
        };
        let sanitized = recovery_lines(&untrusted, None);
        assert!(
            sanitized.iter().all(|l| !l.chars().any(char::is_control)),
            "control bytes must be escaped in CLI recovery lines: {sanitized:?}"
        );
    }
}
