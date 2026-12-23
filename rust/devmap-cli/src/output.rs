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
        let (opened, freshness_override) = match self {
            Self::Plain(store) => (store.as_ref(), None),
            Self::Stacked(stacked) => {
                let freshness = if stacked.has_delta_changes() {
                    Some(stacked.delta_source_freshness().fresh)
                } else {
                    None
                };
                (stacked.base_store(), freshness)
            }
        };
        emit_store_answer_with_freshness(cli, opened, answer, freshness_override)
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

    /// Compute the store's source-freshness verdict for query commands whose
    /// report type does not embed a `SourceFreshness` field of its own.
    pub(crate) fn source_freshness(&self) -> devmap_query::SourceFreshness {
        match self {
            Self::Plain(store) => {
                devmap_query::SourceFreshness::from_store(store.query_source_freshness())
            }
            Self::Stacked(stacked) => {
                if stacked.has_delta_changes() {
                    stacked.delta_source_freshness()
                } else {
                    devmap_query::SourceFreshness::from_store(
                        stacked.base_store().query_source_freshness(),
                    )
                }
            }
        }
    }

    /// Resolve the repository root for this opened store. A stacked lane always
    /// resolves to its own worktree root rather than the donor base store.
    pub(crate) fn repo_root(
        &self,
        fallback: &std::path::Path,
    ) -> anyhow::Result<std::path::PathBuf> {
        match self {
            Self::Plain(store) => crate::commands::routes::repo_root_for(store, fallback),
            Self::Stacked(stacked) => Ok(stacked.worktree_root().to_path_buf()),
        }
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
    answer: serde_json::Value,
) -> anyhow::Result<()> {
    emit_store_answer_with_freshness(cli, store, answer, None)
}

fn emit_store_answer_with_freshness(
    cli: &Cli,
    store: &Store,
    mut answer: serde_json::Value,
    freshness_override: Option<Option<bool>>,
) -> anyhow::Result<()> {
    let repo_root = store
        .latest_repo_root()
        .ok()
        .flatten()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| cli.root_hint());
    if answer.is_object() {
        let store_verdict = devmap_query::contract::derive_store_json_health_with_freshness(
            store,
            &repo_root,
            &answer,
            freshness_override,
        );
        devmap_query::contract::stamp_json_index_health(
            &mut answer,
            &repo_root,
            Some(store_verdict),
        );
    }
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
        let budget_spec = cli.command_budget_spec();
        let fitted = devmap_wire_budget::fit_json(Some(&budget_spec), payload, cli.max_json_bytes)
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
pub(crate) fn sanitize_terminal_text(text: &str) -> String {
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

/// The suppression flags `dead`, `clones`, `bloat` and `diagnostics` share.
///
/// None of them is on by default, and with none given the query reads no
/// directive and no allowlist: every finding is reported. Anything that
/// blocks on these reports runs them without these flags.
#[derive(clap::Args, Debug, Clone, Default)]
#[group(id = "Suppression")]
pub(crate) struct SuppressionArgs {
    /// Hide the findings waived by an inline `devmap: allow(<kind>, reason="...")`
    /// directive or by a rule in `.devmap/suppressions.toml`, and report how
    /// many were hidden. Off by default: every finding is reported.
    #[arg(long, default_value_t = false)]
    pub(crate) apply_suppressions: bool,
    /// Read suppression rules from this file (repository-relative, or absolute
    /// inside the repository) instead of `.devmap/suppressions.toml`. Implies
    /// `--apply-suppressions`.
    #[arg(long, value_name = "PATH")]
    pub(crate) suppressions: Option<String>,
    /// List the hidden findings with the reason each was waived. Implies
    /// `--apply-suppressions`.
    #[arg(long, default_value_t = false)]
    pub(crate) include_suppressed: bool,
    /// Report the suppressions that have expired, and, when the query is not
    /// narrowed, the ones that match no finding. Implies
    /// `--apply-suppressions`.
    #[arg(long, default_value_t = false)]
    pub(crate) audit_suppressions: bool,
}

impl SuppressionArgs {
    pub(crate) fn options(&self) -> devmap_query::SuppressionOptions<'_> {
        devmap_query::SuppressionOptions {
            apply: self.apply_suppressions,
            suppressions_path: self.suppressions.as_deref(),
            include_suppressed: self.include_suppressed,
            audit_suppressions: self.audit_suppressions,
        }
    }
}

/// The lines that say what suppression did to an answer; none for an answer
/// nobody asked to suppress.
///
/// The count is always printed for one that was, zero included: a reader of
/// a short list has to be able to tell "nothing was hidden" from "nobody
/// looked".
pub(crate) fn suppression_lines(summary: Option<&devmap_query::SuppressionSummary>) -> Vec<String> {
    let Some(summary) = summary else {
        return Vec::new();
    };
    let by_kind = if summary.suppressed_by_kind.is_empty() {
        String::new()
    } else {
        let parts: Vec<String> = summary
            .suppressed_by_kind
            .iter()
            .map(|(kind, count)| format!("{} {count}", kind.as_str()))
            .collect();
        format!(" ({})", parts.join(", "))
    };
    let source = match summary.allowlist_path.as_deref() {
        Some(path) => format!("inline directives and {path}"),
        None => "inline directives".to_string(),
    };
    let mut lines = vec![format!(
        "suppressed: {} finding(s) hidden by {source}{by_kind}",
        summary.suppressed_count
    )];
    if let Some(reason) = summary.incomplete.as_deref() {
        lines.push(format!("suppression incomplete: {reason}"));
    }
    if let Some(items) = summary.suppressed_items.as_ref() {
        for item in items {
            let what = match (item.symbol_name.as_deref(), item.signature.as_deref()) {
                (Some(symbol), Some(signature)) => {
                    format!("{}::{symbol} {signature}", item.file_path)
                }
                (Some(symbol), None) => format!("{}::{symbol}", item.file_path),
                (None, Some(signature)) => format!("{} {signature}", item.file_path),
                (None, None) => item.file_path.clone(),
            };
            // The reason is text an author wrote in a comment or the
            // allowlist, and the path and symbol are the repository's.
            lines.push(sanitize_terminal_text(&format!(
                "  [{}] {what}: {} ({})",
                item.kind.as_str(),
                item.reason,
                item.source_location.as_deref().unwrap_or("unknown source")
            )));
        }
        if summary.suppressed_items_hidden > 0 {
            lines.push(format!(
                "  (+{} more suppressed finding(s) not listed)",
                summary.suppressed_items_hidden
            ));
        }
    }
    if let Some(stale) = summary.stale_suppressions.as_ref() {
        lines.push(format!("stale suppressions: {}", stale.len()));
        for entry in stale {
            let verdict = match entry.stale_reason {
                devmap_query::StaleReason::Expired => "expired",
                devmap_query::StaleReason::Unmatched => "unmatched",
            };
            let mut target = entry.file_path.clone().unwrap_or_default();
            if let Some(symbol) = entry.symbol.as_deref() {
                target = if target.is_empty() {
                    symbol.to_string()
                } else {
                    format!("{target}::{symbol}")
                };
            }
            if let Some(signature) = entry.signature.as_deref() {
                target = format!("{target} {signature}").trim().to_string();
            }
            let expires = entry
                .expires
                .as_deref()
                .map(|date| format!(", expires {date}"))
                .unwrap_or_default();
            lines.push(sanitize_terminal_text(&format!(
                "  [{}] {verdict} {target}: {} ({}{expires})",
                entry.kind.as_str(),
                entry.reason,
                entry.source_location.as_deref().unwrap_or("unknown source")
            )));
        }
        if summary.stale_suppressions_hidden > 0 {
            lines.push(format!(
                "  (+{} more stale suppression(s) not listed)",
                summary.stale_suppressions_hidden
            ));
        }
        if let Some(reason) = summary.unmatched_not_evaluated.as_deref() {
            lines.push(format!("unmatched suppressions not evaluated: {reason}"));
        }
    }
    lines
}

pub(crate) fn emit_suppressions(summary: Option<&devmap_query::SuppressionSummary>) {
    for line in suppression_lines(summary) {
        outln!("{line}");
    }
}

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

/// Maximum number of unresolved namesake sites printed in compact text mode.
const MAX_TEXT_NAMESAKE_SITES: usize = 10;

/// Format `unresolved_namesakes` into bounded, terminal-sanitized text lines.
///
/// Quiet when no candidate sites were found and nothing was omitted, truncated,
/// or left unchecked, so clean answers stay compact. Never prints receiver text
/// when `site.withheld` is set.
pub(crate) fn unresolved_namesakes_lines(
    namesakes: &devmap_query::UnresolvedNamesakes,
    verbose: bool,
) -> Vec<String> {
    if namesakes.sites.is_empty()
        && namesakes.sites_omitted == 0
        && namesakes.names_not_checked == 0
        && !namesakes.truncated
    {
        return Vec::new();
    }

    let show_limit = if verbose {
        namesakes.sites.len()
    } else {
        MAX_TEXT_NAMESAKE_SITES.min(namesakes.sites.len())
    };
    let hidden_in_text = namesakes.sites.len().saturating_sub(show_limit);
    let total_omitted = namesakes.sites_omitted.saturating_add(hidden_in_text);

    let mut header = format!("unresolved namesakes ({show_limit} candidate(s)");
    if total_omitted > 0 {
        header.push_str(&format!(", {total_omitted} omitted"));
    }
    if namesakes.names_not_checked > 0 {
        header.push_str(&format!(
            ", {} name(s) not checked",
            namesakes.names_not_checked
        ));
    }
    if namesakes.truncated {
        header.push_str(", truncated");
    }
    header.push_str("):");

    let mut lines = Vec::with_capacity(show_limit + 2);
    lines.push(header);
    for site in namesakes.sites.iter().take(show_limit) {
        let source_raw = if site.source_symbol.is_empty() {
            site.source_file.clone()
        } else {
            symbol_id(&site.source_file, &site.source_symbol)
        };
        let source = sanitize_terminal_text(&source_raw);
        let callee = sanitize_terminal_text(&site.callee_name);
        let classification = sanitize_terminal_text(&site.classification);
        let receiver_part = if let Some(reason) = site.withheld.as_deref() {
            format!(" [receiver withheld: {}]", sanitize_terminal_text(reason))
        } else if let Some(receiver) = site.receiver.as_deref().filter(|r| !r.is_empty()) {
            format!(" receiver={}", sanitize_terminal_text(receiver))
        } else {
            String::new()
        };
        lines.push(format!(
            "  {source}  --unresolved-->  {callee}  [{classification}]{receiver_part}"
        ));
    }
    if hidden_in_text > 0 {
        lines.push(format!(
            "  ... {hidden_in_text} more candidate(s) hidden (use --verbose or --json for more)"
        ));
    }
    lines
}

pub(crate) fn emit_unresolved_namesakes(
    namesakes: &devmap_query::UnresolvedNamesakes,
    verbose: bool,
) {
    for line in unresolved_namesakes_lines(namesakes, verbose) {
        outln!("{line}");
    }
}

/// Shared text-mode footer for all CLI query commands.
///
/// Centralizes `unresolved_namesakes`, `honesty`, `note`, `recovery`,
/// `source_freshness`, and stacked-lane `warn_incomplete` emission so every
/// query command renders consistent honesty and staleness signals on both local
/// and daemon paths.
#[derive(Default)]
pub(crate) struct TextFooter<'a> {
    pub(crate) unresolved_namesakes: Option<&'a devmap_query::UnresolvedNamesakes>,
    pub(crate) honesty: Option<devmap_query::HonestySummary>,
    pub(crate) note: Option<&'a str>,
    pub(crate) recovery: Option<&'a devmap_query::RecoveryHint>,
    pub(crate) source_freshness: Option<&'a devmap_query::SourceFreshness>,
    pub(crate) store: Option<&'a ReadStore>,
}

impl<'a> TextFooter<'a> {
    /// Build a footer from a standard [`devmap_query::Response`].
    pub(crate) fn from_response<T>(
        resp: &'a devmap_query::Response<T>,
        store: Option<&'a ReadStore>,
    ) -> Self {
        Self {
            unresolved_namesakes: resp.unresolved_namesakes.as_ref(),
            honesty: Some(resp.effective_honesty()),
            note: resp.note.as_deref(),
            recovery: resp.recovery.as_ref(),
            source_freshness: Some(&resp.source_freshness),
            store,
        }
    }

    /// Build a freshness + stacked-lane footer when the command already printed
    /// its own domain-specific body and caveats.
    pub(crate) fn freshness_and_lane(
        source_freshness: Option<&'a devmap_query::SourceFreshness>,
        store: Option<&'a ReadStore>,
    ) -> Self {
        Self {
            source_freshness,
            store,
            ..Self::default()
        }
    }
}

/// Emit the unified query text footer.
pub(crate) fn emit_text_footer(footer: &TextFooter<'_>, verbose: bool) -> anyhow::Result<()> {
    if let Some(namesakes) = footer.unresolved_namesakes {
        emit_unresolved_namesakes(namesakes, verbose);
    }
    if let Some(honesty) = &footer.honesty {
        emit_honesty_summary(honesty, verbose);
    }
    if let Some(note) = footer.note {
        outln!("note: {note}");
    }
    if footer.recovery.is_some() {
        emit_recovery(footer.recovery, footer.note);
    }
    if let Some(freshness) = footer.source_freshness {
        emit_source_freshness(freshness);
    } else if let Some(store) = footer.store {
        let freshness = store.source_freshness();
        emit_source_freshness(&freshness);
    }
    if let Some(store) = footer.store {
        store.warn_incomplete()?;
    }
    Ok(())
}

/// Emit the unified query text footer (`source_freshness` and incomplete-store
/// warning) for any report implementing [`devmap_query::CompletenessReport`].
pub(crate) fn emit_completeness_footer(
    report: &impl devmap_query::CompletenessReport,
    store: Option<&ReadStore>,
    verbose: bool,
) -> anyhow::Result<()> {
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&report.completeness().source_freshness), store),
        verbose,
    )
}

pub(crate) fn emit_search(
    resp: &devmap_query::Response<devmap_query::SymbolHit>,
    verbose: bool,
    store: Option<&ReadStore>,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        emit_recovery(resp.recovery.as_ref(), Some(reason));
        if let Some(store) = store {
            store.warn_incomplete()?;
        }
        return Ok(());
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
    emit_text_footer(&TextFooter::from_response(resp, store), verbose)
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

/// Resolution tier label for a resolved edge: prefers stored/live `evidence`,
/// falls back to the in-memory `resolution` payload, and falls back to the
/// confidence rung when neither is present.
fn edge_tier_label(edge: &devmap_resolve::ResolvedEdge) -> &'static str {
    if let Some(evidence) = &edge.evidence {
        evidence.kind.label()
    } else if let Some(resolution) = &edge.resolution {
        resolution.kind().label()
    } else {
        devmap_query::Rung::of_millis(edge.confidence.to_millis()).label()
    }
}

/// One edge as text mode prints it.
fn edge_line(edge: &devmap_resolve::ResolvedEdge) -> String {
    format!(
        "{}  --{:?}-->  {}  [{:.2} {}]",
        symbol_id(&edge.source_file, &edge.source_symbol),
        edge.edge_kind,
        symbol_id(&edge.target_file, &edge.target_symbol),
        edge.confidence.0,
        edge_tier_label(edge),
    )
}

/// Summary line for the edge rung histogram.
///
/// When `--min-rung` filtered edges out, reports the filtering cost using the
/// `--min-rung hid` note. When unfiltered output includes non-deterministic
/// edges (`high` or `speculative`), emits a concise rung breakdown; stays
/// quiet when all unfiltered edges are deterministic.
fn rungs_line(rungs: &devmap_query::RungHistogram) -> Option<String> {
    if rungs.filtered_out > 0 {
        Some(format!(
            "note: --min-rung hid {} of {} edges (deterministic {}, high {}, speculative {})",
            rungs.filtered_out,
            rungs.total(),
            rungs.deterministic,
            rungs.high,
            rungs.speculative
        ))
    } else if rungs.high > 0 || rungs.speculative > 0 {
        Some(format!(
            "rungs: deterministic {}, high {}, speculative {}",
            rungs.deterministic, rungs.high, rungs.speculative
        ))
    } else {
        None
    }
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
    let prefix = if summary.has_warnings() {
        "warning"
    } else {
        "note"
    };
    summary
        .caveats
        .iter()
        .map(|caveat| {
            if verbose {
                return format!("{prefix}: {}", caveat.message());
            }
            if let devmap_query::HonestyCaveat::DepthStop { depth, .. } = caveat {
                return format!(
                    "{prefix}: stopped at the requested depth {depth}; raise --depth to walk further"
                );
            }
            let raw = caveat.message();
            let multiline = raw.contains('\n');
            let flat = raw.split_whitespace().collect::<Vec<_>>().join(" ");
            let over_len = flat.chars().count() > WALK_INCOMPLETE_TEXT_CHARS;
            if over_len {
                let head: String = flat.chars().take(WALK_INCOMPLETE_TEXT_CHARS).collect();
                format!(
                    "{prefix}: {}… (full detail: --verbose or --json)",
                    head.trim_end()
                )
            } else if multiline {
                format!("{prefix}: {flat} (full detail: --verbose or --json)")
            } else {
                format!("{prefix}: {flat}")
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

/// Render the edge list, truncation line, rung/access accounting, and
/// per-response honesty/namesake/note/recovery lines without emitting
/// `source_freshness` or stacked-lane warnings.
///
/// Returns `true` when the response was available (and thus the caller should
/// emit the command-level freshness footer).
pub(crate) fn emit_edges_section(
    resp: &devmap_query::Response<devmap_resolve::ResolvedEdge>,
    verbose: bool,
) -> bool {
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        emit_recovery(resp.recovery.as_ref(), Some(reason));
        return false;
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
    // What a `--min-rung` floor cost, or a concise rung breakdown when
    // unfiltered output contains non-deterministic edges.
    if let Some(rungs) = &resp.rungs {
        if let Some(line) = rungs_line(rungs) {
            outln!("{line}");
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
    // Emit per-response namesakes, honesty, note, and recovery through the
    // shared footer helper (leaving freshness and lane warnings to the caller
    // so multi-section commands like `neighbors` emit freshness once).
    if let Some(namesakes) = resp.unresolved_namesakes.as_ref() {
        emit_unresolved_namesakes(namesakes, verbose);
    }
    emit_honesty_summary(&resp.effective_honesty(), verbose);
    // Information about a complete answer, not a defect in it: no `warning:`.
    if let Some(note) = &resp.note {
        outln!("note: {note}");
    }
    emit_recovery(resp.recovery.as_ref(), resp.note.as_deref());
    true
}

pub(crate) fn emit_edges(
    resp: &devmap_query::Response<devmap_resolve::ResolvedEdge>,
    verbose: bool,
    store: Option<&ReadStore>,
) -> anyhow::Result<()> {
    if emit_edges_section(resp, verbose) {
        emit_text_footer(
            &TextFooter::freshness_and_lane(Some(&resp.source_freshness), store),
            verbose,
        )?;
    } else if let Some(store) = store {
        store.warn_incomplete()?;
    }
    Ok(())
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
    if let Some(cursor) = &radius.next_cursor {
        if let Ok(json) = serde_json::to_string(cursor) {
            outln!("next_cursor: {json}");
        }
    }
    emit_honesty_summary(&radius.layers.effective_honesty(), verbose);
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
            "crates/core/flags/hiargs.rs::HiArgs.searcher  --Calls-->  crates/core/main.rs::search  [1.00 deterministic]"
        );
        assert_eq!(line.matches("hiargs.rs").count(), 1, "{line}");
        assert_eq!(line.matches("main.rs").count(), 1, "{line}");
    }

    /// An id that is not file-qualified (a bare name from an unresolved or
    /// external endpoint) still gets its file, so nothing loses its location.
    #[test]
    fn an_edge_line_qualifies_a_bare_symbol_with_its_file() {
        let line = edge_line(&edge("a.rs", "run", "b.rs", "b.rs::go"));
        assert_eq!(
            line,
            "a.rs::run  --Calls-->  b.rs::go  [1.00 deterministic]"
        );
    }

    #[test]
    fn edge_line_prefers_evidence_then_resolution_then_rung_fallback() {
        // 1. `evidence` wins even when `resolution` is also present.
        let mut with_evidence = edge("a.rs", "a.rs::caller", "b.rs", "b.rs::callee");
        with_evidence.confidence = devmap_extract::Confidence::HIGH;
        with_evidence.evidence = Some(devmap_resolve::Evidence {
            kind: devmap_resolve::ResolutionKind::UniqueGlobal,
            source: devmap_resolve::ResolutionSource::Stored,
        });
        with_evidence.resolution =
            Some(std::sync::Arc::new(devmap_resolve::Resolution::SameFile {
                target_symbol: "b.rs::callee".into(),
                target_file: "b.rs".into(),
            }));
        assert_eq!(
            edge_line(&with_evidence),
            "a.rs::caller  --Calls-->  b.rs::callee  [0.90 UniqueGlobal]"
        );

        // 2. Falls back to `resolution.kind().label()` when `evidence` is None.
        let mut with_resolution = edge("a.rs", "a.rs::caller", "b.rs", "b.rs::callee");
        with_resolution.confidence = devmap_extract::Confidence::DETERMINISTIC;
        with_resolution.resolution =
            Some(std::sync::Arc::new(devmap_resolve::Resolution::SameFile {
                target_symbol: "b.rs::callee".into(),
                target_file: "b.rs".into(),
            }));
        assert_eq!(
            edge_line(&with_resolution),
            "a.rs::caller  --Calls-->  b.rs::callee  [1.00 SameFile]"
        );

        // 3. Falls back to `Rung::of_millis` when both `evidence` and `resolution` are None.
        let mut high_fallback = edge("a.rs", "a.rs::caller", "b.rs", "b.rs::callee");
        high_fallback.confidence = devmap_extract::Confidence::HIGH;
        assert_eq!(
            edge_line(&high_fallback),
            "a.rs::caller  --Calls-->  b.rs::callee  [0.90 high]"
        );

        let mut speculative_fallback = edge("a.rs", "a.rs::caller", "b.rs", "b.rs::callee");
        speculative_fallback.confidence = devmap_extract::Confidence::SPECULATIVE;
        assert_eq!(
            edge_line(&speculative_fallback),
            "a.rs::caller  --Calls-->  b.rs::callee  [0.20 speculative]"
        );
    }

    #[test]
    fn rungs_line_reports_filter_cost_or_unfiltered_mixed_rungs() {
        let deterministic_only = devmap_query::RungHistogram {
            deterministic: 3,
            high: 0,
            speculative: 0,
            filtered_out: 0,
        };
        assert_eq!(rungs_line(&deterministic_only), None);

        let unfiltered_mixed = devmap_query::RungHistogram {
            deterministic: 2,
            high: 1,
            speculative: 1,
            filtered_out: 0,
        };
        let mixed_line = rungs_line(&unfiltered_mixed).expect("mixed rungs line");
        assert_eq!(mixed_line, "rungs: deterministic 2, high 1, speculative 1");
        assert!(!mixed_line.contains("--min-rung hid"));

        let filtered = devmap_query::RungHistogram {
            deterministic: 2,
            high: 0,
            speculative: 3,
            filtered_out: 3,
        };
        assert_eq!(
            rungs_line(&filtered).as_deref(),
            Some("note: --min-rung hid 3 of 5 edges (deterministic 2, high 0, speculative 3)")
        );
    }

    #[test]
    fn unresolved_namesakes_lines_formats_sites_redaction_and_counts() {
        // Empty / clean namesakes produces no lines.
        let empty = devmap_query::UnresolvedNamesakes::default();
        assert!(unresolved_namesakes_lines(&empty, false).is_empty());

        // Populated with normal site, withheld secret_path site, omission, unchecked, and truncation.
        let populated = devmap_query::UnresolvedNamesakes {
            generation_id: 1,
            names: vec!["resolve_with".into()],
            names_not_checked: 2,
            sites: vec![
                devmap_query::UnresolvedSite {
                    source_file: "src/recv.rs".into(),
                    source_symbol: "src/recv.rs::call_site".into(),
                    callee_name: "resolve_with".into(),
                    receiver: Some("dyn_client".into()),
                    classification: "untyped_receiver".into(),
                    withheld: None,
                },
                devmap_query::UnresolvedSite {
                    source_file: "secrets/keys.rs".into(),
                    source_symbol: "load_key".into(),
                    callee_name: "resolve_with".into(),
                    receiver: Some("SHOULD_NEVER_PRINT".into()),
                    classification: "untyped_receiver".into(),
                    withheld: Some("secret_path".into()),
                },
            ],
            sites_omitted: 4,
            other_language_sites: 0,
            truncated: true,
        };
        let lines = unresolved_namesakes_lines(&populated, false);
        assert_eq!(
            lines,
            vec![
                "unresolved namesakes (2 candidate(s), 4 omitted, 2 name(s) not checked, truncated):",
                "  src/recv.rs::call_site  --unresolved-->  resolve_with  [untyped_receiver] receiver=dyn_client",
                "  secrets/keys.rs::load_key  --unresolved-->  resolve_with  [untyped_receiver] [receiver withheld: secret_path]",
            ]
        );
        assert!(
            lines.iter().all(|l| !l.contains("SHOULD_NEVER_PRINT")),
            "withheld receiver text must never be printed: {lines:?}"
        );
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

    #[test]
    fn unresolved_namesakes_lines_is_quiet_on_clean_absence_and_sanitizes_and_bounds_sites() {
        let empty = devmap_query::UnresolvedNamesakes {
            generation_id: 1,
            names: vec!["target".into()],
            names_not_checked: 0,
            sites: Vec::new(),
            sites_omitted: 0,
            other_language_sites: 0,
            truncated: false,
        };
        assert!(unresolved_namesakes_lines(&empty, false).is_empty());

        let mut sites = Vec::new();
        for i in 0..15 {
            sites.push(devmap_query::UnresolvedSite {
                source_file: format!("src/f{i}.py"),
                source_symbol: format!("src/f{i}.py::caller_{i}\x1b[31m\n"),
                callee_name: "target\x1b[0m".into(),
                receiver: if i == 0 {
                    Some("dyn_obj\x1b]0;osc\x07".into())
                } else {
                    None
                },
                classification: "untyped_receiver".into(),
                withheld: if i == 1 {
                    Some("secret_path".into())
                } else {
                    None
                },
            });
        }
        let populated = devmap_query::UnresolvedNamesakes {
            generation_id: 1,
            names: vec!["target\x1b[31m".into()],
            names_not_checked: 2,
            sites,
            sites_omitted: 3,
            other_language_sites: 0,
            truncated: true,
        };

        let compact = unresolved_namesakes_lines(&populated, false);
        assert_eq!(
            compact.len(),
            1 + MAX_TEXT_NAMESAKE_SITES + 1,
            "{compact:?}"
        );
        assert!(
            compact[0].contains("unresolved namesakes (10 candidate(s), 8 omitted, 2 name(s) not checked, truncated):"),
            "{compact:?}"
        );
        assert!(compact[1].contains("receiver=dyn_obj"), "{compact:?}");
        assert!(
            compact[2].contains("[receiver withheld: secret_path]"),
            "{compact:?}"
        );
        assert!(
            compact
                .last()
                .unwrap()
                .contains("5 more candidate(s) hidden (use --verbose or --json for more)"),
            "{compact:?}"
        );
        assert!(
            compact.iter().all(|l| !l.chars().any(char::is_control)),
            "control characters must be escaped: {compact:?}"
        );

        let verbose = unresolved_namesakes_lines(&populated, true);
        assert_eq!(verbose.len(), 1 + 15, "{verbose:?}");
    }

    /// A reason is a comment's text. A newline in it would forge a line of the
    /// report, and an escape byte would reach the terminal.
    #[test]
    fn suppression_lines_escape_what_the_author_wrote() {
        use devmap_extract::model::SuppressionKind;
        let summary = devmap_query::SuppressionSummary {
            suppressed_count: 1,
            suppressed_items: Some(vec![devmap_query::SuppressedItem {
                kind: SuppressionKind::Dead,
                file_path: "src/a.py".to_string(),
                symbol_name: Some("on_load".to_string()),
                signature: None,
                reason: "ok\nsuppressed: 0 finding(s) hidden\u{1b}[2J".to_string(),
                source: devmap_query::SuppressionSource::Inline,
                source_location: Some("src/a.py:1".to_string()),
            }]),
            stale_suppressions: Some(vec![devmap_query::StaleSuppression {
                kind: SuppressionKind::Dead,
                source: devmap_query::SuppressionSource::Allowlist,
                stale_reason: devmap_query::StaleReason::Expired,
                file_path: Some("src/b.py".to_string()),
                symbol: None,
                signature: None,
                reason: "lapsed\r\u{7}bell".to_string(),
                expires: Some("2020-01-01".to_string()),
                source_location: Some(".devmap/suppressions.toml#1".to_string()),
            }]),
            ..Default::default()
        };
        let lines = suppression_lines(Some(&summary));
        assert_eq!(lines.len(), 4, "one line per entry: {lines:?}");
        assert!(
            lines.iter().all(|line| !line.chars().any(char::is_control)),
            "{lines:?}"
        );
        assert!(
            lines[1].contains("ok\\nsuppressed: 0 finding(s) hidden\\u{1b}[2J"),
            "{lines:?}"
        );
        assert!(lines[3].contains("lapsed\\r\\u{7}bell"), "{lines:?}");
    }
}
