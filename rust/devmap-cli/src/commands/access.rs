use std::collections::HashSet;
use std::path::Path;

use devmap_extract::model::EdgeKind;
use devmap_query::{
    AccessMode, AccessQuery, AccessQueryDirection, Request, ResolutionAvailability, Response,
};
use devmap_resolve::model::ResolvedEdge;

use crate::cli::Cli;
use crate::output::{
    emit_store_answer, emit_truncation, emit_unavailable, open_for_read, ReadStore, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Access")]
pub(crate) struct Args {
    /// Symbol, field, or repository-relative file path to analyze read/write provenance for.
    pub(crate) target: String,
    /// Maximum traversal depth for inbound access sites (provenance mode).
    #[arg(long, default_value_t = 2)]
    pub(crate) depth: usize,
    /// Maximum token budget for the underlying graph walk.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Maximum number of access sites to return per list (provenance mode).
    #[arg(short, long, default_value_t = 50)]
    pub(crate) limit: usize,
    /// Bi-directional query direction (`targets`, `accessors`, or `both`).
    /// When set (along with or independently of `--mode`, `--min-confidence`,
    /// or `--min-rung`), runs the bi-directional `StoreQueryEngine::accesses`
    /// query with pre-filter `AccessAccounting`.
    #[arg(long)]
    pub(crate) direction: Option<String>,
    /// Optional access-mode filter (`read`, `write`, `read_write`, `unrecorded`),
    /// comma-separated or repeated.
    #[arg(long = "mode", value_delimiter = ',')]
    pub(crate) modes: Vec<String>,
    /// Minimum edge confidence for bi-directional access queries.
    #[arg(long)]
    pub(crate) min_confidence: Option<f32>,
    /// Keep only edges at or above a named rung on the resolution ladder:
    /// `deterministic`, `high`, or `speculative`.
    #[arg(long)]
    pub(crate) min_rung: Option<String>,
}

fn emit_access_section(label: &str, resp: &Response<ResolvedEdge>, verbose: bool) {
    outln!("{label}:");
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        return;
    }
    for edge in &resp.items {
        let mode = edge.access_mode.unwrap_or(AccessMode::Unrecorded).label();
        if verbose {
            outln!(
                "  [{mode}] {} ({}) -> {} ({})  conf={:.2}",
                edge.source_symbol,
                edge.source_file,
                edge.target_symbol,
                edge.target_file,
                edge.confidence.0
            );
        } else {
            outln!(
                "  [{mode}] {} -> {}  ({:.2})",
                edge.source_symbol,
                edge.target_symbol,
                edge.confidence.0
            );
        }
    }
    if let Some(accounting) = &resp.access_accounting {
        outln!(
            "  accounting: read={} write={} read_write={} unrecorded={} filtered_out={} sites_omitted={} truncated={}",
            accounting.read,
            accounting.write,
            accounting.read_write,
            accounting.unrecorded,
            accounting.filtered_out,
            accounting.sites_omitted,
            accounting.truncated
        );
    }
    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
    if let Some(reason) = &resp.walk_incomplete {
        outln!("warning: {reason}");
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AccessSite {
    pub(crate) file_path: String,
    pub(crate) symbol: String,
    pub(crate) target_file: String,
    pub(crate) target_symbol: String,
    pub(crate) edge_kind: EdgeKind,
    pub(crate) access_kind: &'static str,
    pub(crate) confidence: f32,
}

impl AccessSite {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "file_path": self.file_path,
            "symbol": self.symbol,
            "target_file": self.target_file,
            "target_symbol": self.target_symbol,
            "edge_kind": self.edge_kind,
            "access_kind": self.access_kind,
            "confidence": self.confidence,
        })
    }
}

#[derive(Debug, Clone)]
pub(crate) struct AccessReport {
    pub(crate) target: String,
    pub(crate) resolution: String,
    pub(crate) reads: Vec<AccessSite>,
    pub(crate) writes: Vec<AccessSite>,
    pub(crate) writers: Vec<AccessSite>,
    pub(crate) read_count: usize,
    pub(crate) write_count: usize,
    pub(crate) writer_count: usize,
    pub(crate) shown: usize,
    pub(crate) total: usize,
    pub(crate) hidden: usize,
    pub(crate) truncated: bool,
    pub(crate) walk_incomplete: bool,
    pub(crate) walk_incomplete_reason: Option<String>,
    pub(crate) unrecorded_sites: usize,
    pub(crate) tokens_used: u32,
}

impl AccessReport {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "target": self.target,
            "resolution": self.resolution,
            "reads": self.reads.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "writes": self.writes.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "writers": self.writers.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "read_count": self.read_count,
            "write_count": self.write_count,
            "writer_count": self.writer_count,
            "shown": self.shown,
            "total": self.total,
            "hidden": self.hidden,
            "truncated": self.truncated,
            "walk_incomplete": self.walk_incomplete,
            "unrecorded_sites": self.unrecorded_sites,
            "tokens_used": self.tokens_used,
        });
        if let (Some(map), Some(reason)) = (obj.as_object_mut(), &self.walk_incomplete_reason) {
            map.insert("walk_incomplete_reason".into(), serde_json::json!(reason));
        }
        obj
    }
}

#[derive(Debug, Clone)]
pub(crate) struct WritersReport {
    pub(crate) target: String,
    pub(crate) resolution: String,
    pub(crate) writers: Vec<AccessSite>,
    pub(crate) writer_count: usize,
    pub(crate) shown: usize,
    pub(crate) total: usize,
    pub(crate) hidden: usize,
    pub(crate) truncated: bool,
    pub(crate) walk_incomplete: bool,
    pub(crate) walk_incomplete_reason: Option<String>,
    pub(crate) unrecorded_sites: usize,
    pub(crate) tokens_used: u32,
}

impl WritersReport {
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "target": self.target,
            "resolution": self.resolution,
            "writers": self.writers.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "writer_count": self.writer_count,
            "shown": self.shown,
            "total": self.total,
            "hidden": self.hidden,
            "truncated": self.truncated,
            "walk_incomplete": self.walk_incomplete,
            "unrecorded_sites": self.unrecorded_sites,
            "tokens_used": self.tokens_used,
        });
        if let (Some(map), Some(reason)) = (obj.as_object_mut(), &self.walk_incomplete_reason) {
            map.insert("walk_incomplete_reason".into(), serde_json::json!(reason));
        }
        obj
    }
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let use_bidirectional = args.direction.is_some()
        || !args.modes.is_empty()
        || args.min_confidence.is_some()
        || args.min_rung.is_some();

    if use_bidirectional {
        let direction_raw = args.direction.as_deref().unwrap_or("both");
        let direction = AccessQueryDirection::parse(direction_raw).ok_or_else(|| {
            anyhow::anyhow!(
                "unknown --direction {:?}; expected one of: targets, accessors, both",
                direction_raw
            )
        })?;
        let parsed_modes = if args.modes.is_empty() {
            None
        } else {
            let mut out = Vec::with_capacity(args.modes.len());
            for raw in &args.modes {
                let mode = AccessMode::parse(raw).ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown --mode {:?}; expected one of: read, write, read_write, unrecorded",
                        raw
                    )
                })?;
                out.push(mode);
            }
            Some(out)
        };

        let store = open_for_read(cli)?;
        let engine = store.engine();
        let resp = engine.accesses(AccessQuery {
            target: args.target.clone(),
            direction,
            modes: parsed_modes,
            token_budget: args.budget,
            min_confidence: args.min_confidence.unwrap_or(0.0),
            min_rung: args.min_rung.as_deref().and_then(devmap_query::Rung::parse),
        })?;

        if cli.json {
            store.emit_answer(cli, serde_json::to_value(&resp)?)?;
        } else {
            if let Some(targets) = &resp.targets {
                emit_access_section("targets", targets, cli.verbose);
            }
            if let Some(accessors) = &resp.accessors {
                emit_access_section("accessors", accessors, cli.verbose);
            }
            store.warn_incomplete()?;
        }
        return Ok(());
    }

    let store = open_for_read(cli)?;
    let report = compute_access(
        &store,
        &cli.root_hint(),
        &args.target,
        args.depth,
        args.budget,
        args.limit,
    )?;
    if cli.json {
        let opened = match &store {
            ReadStore::Plain(s) => s.as_ref(),
            ReadStore::Stacked(stacked) => stacked.base_store(),
        };
        emit_store_answer(cli, opened, report.to_json())?;
    } else {
        emit_access_text(&report);
        store.warn_incomplete()?;
    }
    Ok(())
}

pub(crate) fn compute_access(
    store: &ReadStore,
    repo_root: &Path,
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<AccessReport> {
    let engine = store.engine();
    let req = Request {
        query: target.to_string(),
        token_budget: budget,
        min_confidence: 0.0,
        max_depth: depth,
    };
    let resp = engine.impact(req)?;

    let mut walk_incomplete_reason = resp.walk_incomplete.clone();
    let resolution = match &resp.resolution {
        ResolutionAvailability::Available => "Available".to_string(),
        ResolutionAvailability::Unavailable { reason } => {
            walk_incomplete_reason =
                devmap_analyze::combine_reasons(walk_incomplete_reason, Some(reason.clone()));
            "Unavailable".to_string()
        }
    };
    if let ReadStore::Stacked(stacked) = store {
        if let Some(reason) = stacked.incompleteness_reason()? {
            walk_incomplete_reason =
                devmap_analyze::combine_reasons(walk_incomplete_reason, Some(reason));
        }
    }

    let unrecorded_sites = resp
        .unresolved_namesakes
        .as_ref()
        .map_or(0, |ns| ns.sites.len().saturating_add(ns.sites_omitted));

    let mut all_reads = Vec::new();
    let mut all_writes = Vec::new();
    let mut seen_writers: HashSet<(String, String)> = HashSet::new();
    let mut all_writers = Vec::new();

    for edge in &resp.items {
        let is_write = is_write_edge(repo_root, edge);
        let site = AccessSite {
            file_path: edge.source_file.clone(),
            symbol: edge.source_symbol.clone(),
            target_file: edge.target_file.clone(),
            target_symbol: edge.target_symbol.clone(),
            edge_kind: edge.edge_kind,
            access_kind: if is_write { "write" } else { "read" },
            confidence: edge.confidence.0,
        };
        if is_write {
            let key = (site.file_path.clone(), site.symbol.clone());
            if seen_writers.insert(key) {
                all_writers.push(site.clone());
            }
            all_writes.push(site);
        } else {
            all_reads.push(site);
        }
    }

    let read_count = all_reads.len();
    let write_count = all_writes.len();
    let writer_count = all_writers.len();

    let reads_capped = all_reads.len() > limit;
    let writes_capped = all_writes.len() > limit;
    let writers_capped = all_writers.len() > limit;

    all_reads.truncate(limit);
    all_writes.truncate(limit);
    all_writers.truncate(limit);

    let shown = all_reads.len().saturating_add(all_writes.len());
    let total = read_count
        .saturating_add(write_count)
        .saturating_add(resp.hidden as usize);
    let hidden = total.saturating_sub(shown);
    let truncated = resp.truncated || reads_capped || writes_capped || writers_capped;
    let walk_incomplete = walk_incomplete_reason.is_some();

    Ok(AccessReport {
        target: target.to_string(),
        resolution,
        reads: all_reads,
        writes: all_writes,
        writers: all_writers,
        read_count,
        write_count,
        writer_count,
        shown,
        total,
        hidden,
        truncated,
        walk_incomplete,
        walk_incomplete_reason,
        unrecorded_sites,
        tokens_used: resp.tokens_used,
    })
}

pub(crate) fn compute_writers(
    store: &ReadStore,
    repo_root: &Path,
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<WritersReport> {
    let access = compute_access(store, repo_root, target, depth, budget, limit)?;
    let shown = access.writers.len();
    let total =
        access
            .writer_count
            .saturating_add(if access.truncated { access.hidden } else { 0 });
    let hidden = total.saturating_sub(shown);
    Ok(WritersReport {
        target: access.target,
        resolution: access.resolution,
        writers: access.writers,
        writer_count: access.writer_count,
        shown,
        total,
        hidden,
        truncated: access.truncated,
        walk_incomplete: access.walk_incomplete,
        walk_incomplete_reason: access.walk_incomplete_reason,
        unrecorded_sites: access.unrecorded_sites,
        tokens_used: access.tokens_used,
    })
}

/// Classify whether an inbound edge represents a state write/mutation rather than
/// a read-only call or reference.
pub(crate) fn is_write_edge(repo_root: &Path, edge: &ResolvedEdge) -> bool {
    if edge.edge_kind == EdgeKind::TaintFlow {
        return true;
    }
    let short_source = short_symbol_name(&edge.source_symbol);
    let short_target = short_symbol_name(&edge.target_symbol);
    if has_mutator_prefix(short_source) && edge.edge_kind == EdgeKind::References {
        return true;
    }
    if edge.edge_kind == EdgeKind::References && !short_target.is_empty() {
        if let Some(content) = read_repo_file_bounded(repo_root, &edge.source_file) {
            if contains_assignment_to(&content, short_target) {
                return true;
            }
        }
    }
    false
}

fn short_symbol_name(qualified: &str) -> &str {
    let after_file = qualified.rsplit("::").next().unwrap_or(qualified);
    after_file.rsplit('.').next().unwrap_or(after_file)
}

fn has_mutator_prefix(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "set", "write", "update", "mutate", "modify", "reset", "clear", "delete", "remove",
        "append", "insert", "push", "pop", "store", "put", "inc", "dec", "add",
    ]
    .iter()
    .any(|prefix| {
        lower.starts_with(prefix)
            && (lower.len() == prefix.len()
                || name
                    .as_bytes()
                    .get(prefix.len())
                    .is_some_and(|b| *b == b'_' || b.is_ascii_uppercase()))
    })
}

fn read_repo_file_bounded(repo_root: &Path, rel_path: &str) -> Option<String> {
    if rel_path.is_empty() || rel_path.contains("..") {
        return None;
    }
    let full = repo_root.join(rel_path);
    let meta = std::fs::metadata(&full).ok()?;
    if !meta.is_file() || meta.len() > 256 * 1024 {
        return None;
    }
    std::fs::read_to_string(&full).ok()
}

/// Detect simple assignment/mutation syntax targeting `ident` (e.g. `ident =`,
/// `ident +=`, `ident++`, `ident--`) without mistaking `==`, `!=`, `<=`, `>=`,
/// or `:=` for writes to an existing symbol.
fn contains_assignment_to(source: &str, ident: &str) -> bool {
    if ident.is_empty() {
        return false;
    }
    let bytes = source.as_bytes();
    let ident_bytes = ident.as_bytes();
    let mut start = 0;
    while let Some(pos) = source[start..].find(ident) {
        let idx = start + pos;
        let end = idx + ident_bytes.len();
        let left_ok = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            let rest = source[end..].trim_start_matches([' ', '\t']);
            if rest.starts_with("++")
                || rest.starts_with("--")
                || rest.starts_with("+=")
                || rest.starts_with("-=")
                || rest.starts_with("*=")
                || rest.starts_with("/=")
                || rest.starts_with("%=")
                || rest.starts_with("&=")
                || rest.starts_with("|=")
                || rest.starts_with("^=")
                || (rest.starts_with('=') && !rest.starts_with("=="))
            {
                return true;
            }
        }
        start = end;
    }
    false
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn emit_access_text(report: &AccessReport) {
    outln!(
        "access {}: {} read(s), {} write(s), {} writer(s)",
        report.target,
        report.read_count,
        report.write_count,
        report.writer_count
    );
    for site in &report.writes {
        outln!("  write  {}  {}", site.file_path, site.symbol);
    }
    for site in &report.reads {
        outln!("  read   {}  {}", site.file_path, site.symbol);
    }
    if report.truncated {
        outln!(
            "  truncated: showing {} of {} ({} hidden)",
            report.shown,
            report.total,
            report.hidden
        );
    }
    if report.walk_incomplete {
        if let Some(reason) = &report.walk_incomplete_reason {
            outln!("  walk_incomplete: {reason}");
        } else {
            outln!("  walk_incomplete: true");
        }
    }
    if report.unrecorded_sites > 0 {
        outln!("  unrecorded_sites: {}", report.unrecorded_sites);
    }
}

#[cfg(test)]
mod tests {
    use super::{contains_assignment_to, has_mutator_prefix};

    #[test]
    fn assignment_detector_distinguishes_writes_from_comparisons() {
        assert!(contains_assignment_to("Counter = 1", "Counter"));
        assert!(contains_assignment_to("Counter += 2", "Counter"));
        assert!(contains_assignment_to("Counter++", "Counter"));
        assert!(!contains_assignment_to("if Counter == 1 {}", "Counter"));
        assert!(!contains_assignment_to("if Counter != 1 {}", "Counter"));
        assert!(!contains_assignment_to("Counter := 1", "Counter"));
        assert!(!contains_assignment_to("MyCounter = 1", "Counter"));
    }

    #[test]
    fn mutator_prefix_matches_camel_and_snake_case() {
        assert!(has_mutator_prefix("SetCounter"));
        assert!(has_mutator_prefix("set_counter"));
        assert!(has_mutator_prefix("UpdateState"));
        assert!(!has_mutator_prefix("setup"));
        assert!(!has_mutator_prefix("GetCounter"));
    }
}
