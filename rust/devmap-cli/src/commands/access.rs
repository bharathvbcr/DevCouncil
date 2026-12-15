use std::collections::HashSet;

use devmap_extract::model::EdgeKind;
use devmap_query::{AccessMode, Request, ResolutionAvailability};

use crate::cli::Cli;
use crate::output::{emit_store_answer, open_for_read, ReadStore};

const ALL_ACCESS_MODES: [AccessMode; 4] = [
    AccessMode::Read,
    AccessMode::Write,
    AccessMode::ReadWrite,
    AccessMode::Unrecorded,
];

const WRITER_ACCESS_MODES: [AccessMode; 2] = [AccessMode::Write, AccessMode::ReadWrite];

#[derive(clap::Args)]
#[group(id = "Access")]
pub(crate) struct Args {
    /// Symbol, field, or repository-relative file path to analyze read/write provenance for.
    pub(crate) target: String,
    /// Maximum traversal depth for inbound access sites.
    #[arg(long, default_value_t = 2)]
    pub(crate) depth: usize,
    /// Maximum token budget for the underlying graph walk.
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Maximum number of access sites to return per list.
    #[arg(short, long, default_value_t = 50)]
    pub(crate) limit: usize,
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
    pub(crate) read_writes: Vec<AccessSite>,
    pub(crate) unrecorded: Vec<AccessSite>,
    pub(crate) writers: Vec<AccessSite>,
    pub(crate) read_count: usize,
    pub(crate) write_count: usize,
    pub(crate) read_write_count: usize,
    pub(crate) unrecorded_count: usize,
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
            "read_writes": self.read_writes.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "unrecorded": self.unrecorded.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "writers": self.writers.iter().map(AccessSite::to_json).collect::<Vec<_>>(),
            "read_count": self.read_count,
            "write_count": self.write_count,
            "read_write_count": self.read_write_count,
            "unrecorded_count": self.unrecorded_count,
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
    let store = open_for_read(cli)?;
    let report = compute_access(&store, &args.target, args.depth, args.budget, args.limit)?;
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
    let resp = engine.impact_at_rung(req, None, Some(&ALL_ACCESS_MODES))?;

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

    let mut all_reads = Vec::new();
    let mut all_writes = Vec::new();
    let mut all_read_writes = Vec::new();
    let mut all_unrecorded = Vec::new();
    let mut seen_writers: HashSet<(String, String)> = HashSet::new();
    let mut all_writers = Vec::new();

    for edge in &resp.items {
        let Some(mode) = devmap_query::access::classify_edge(edge) else {
            continue;
        };
        let site = AccessSite {
            file_path: edge.source_file.clone(),
            symbol: edge.source_symbol.clone(),
            target_file: edge.target_file.clone(),
            target_symbol: edge.target_symbol.clone(),
            edge_kind: edge.edge_kind,
            access_kind: mode.label(),
            confidence: edge.confidence.0,
        };
        match mode {
            AccessMode::Read => all_reads.push(site),
            AccessMode::Write => {
                let key = (site.file_path.clone(), site.symbol.clone());
                if seen_writers.insert(key) {
                    all_writers.push(site.clone());
                }
                all_writes.push(site);
            }
            AccessMode::ReadWrite => {
                let key = (site.file_path.clone(), site.symbol.clone());
                if seen_writers.insert(key) {
                    all_writers.push(site.clone());
                }
                all_read_writes.push(site);
            }
            AccessMode::Unrecorded => all_unrecorded.push(site),
        }
    }

    let read_count = all_reads.len();
    let write_count = all_writes.len();
    let read_write_count = all_read_writes.len();
    let unrecorded_count = all_unrecorded.len();
    let writer_count = all_writers.len();

    let accounting_unrecorded = resp
        .access_accounting
        .as_ref()
        .map_or(unrecorded_count, |a| a.unrecorded);
    let unresolved_namesakes = resp
        .unresolved_namesakes
        .as_ref()
        .map_or(0, |ns| ns.sites.len().saturating_add(ns.sites_omitted));
    let unrecorded_sites = accounting_unrecorded.saturating_add(unresolved_namesakes);

    let reads_capped = all_reads.len() > limit;
    let writes_capped = all_writes.len() > limit;
    let read_writes_capped = all_read_writes.len() > limit;
    let unrecorded_capped = all_unrecorded.len() > limit;
    let writers_capped = all_writers.len() > limit;

    all_reads.truncate(limit);
    all_writes.truncate(limit);
    all_read_writes.truncate(limit);
    all_unrecorded.truncate(limit);
    all_writers.truncate(limit);

    let shown = all_reads
        .len()
        .saturating_add(all_writes.len())
        .saturating_add(all_read_writes.len())
        .saturating_add(all_unrecorded.len());
    let total = read_count
        .saturating_add(write_count)
        .saturating_add(read_write_count)
        .saturating_add(unrecorded_count)
        .saturating_add(resp.hidden as usize);
    let hidden = total.saturating_sub(shown);
    let accounting_truncated = resp.access_accounting.as_ref().is_some_and(|a| a.truncated);
    let truncated = resp.truncated
        || accounting_truncated
        || reads_capped
        || writes_capped
        || read_writes_capped
        || unrecorded_capped
        || writers_capped;
    let walk_incomplete = walk_incomplete_reason.is_some();

    Ok(AccessReport {
        target: target.to_string(),
        resolution,
        reads: all_reads,
        writes: all_writes,
        read_writes: all_read_writes,
        unrecorded: all_unrecorded,
        writers: all_writers,
        read_count,
        write_count,
        read_write_count,
        unrecorded_count,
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
    target: &str,
    depth: usize,
    budget: u32,
    limit: usize,
) -> anyhow::Result<WritersReport> {
    let engine = store.engine();
    let req = Request {
        query: target.to_string(),
        token_budget: budget,
        min_confidence: 0.0,
        max_depth: depth,
    };
    let resp = engine.impact_at_rung(req, None, Some(&WRITER_ACCESS_MODES))?;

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

    let mut seen_writers: HashSet<(String, String)> = HashSet::new();
    let mut all_writers = Vec::new();
    for edge in &resp.items {
        let Some(mode) = devmap_query::access::classify_edge(edge) else {
            continue;
        };
        if !matches!(mode, AccessMode::Write | AccessMode::ReadWrite) {
            continue;
        }
        let site = AccessSite {
            file_path: edge.source_file.clone(),
            symbol: edge.source_symbol.clone(),
            target_file: edge.target_file.clone(),
            target_symbol: edge.target_symbol.clone(),
            edge_kind: edge.edge_kind,
            access_kind: mode.label(),
            confidence: edge.confidence.0,
        };
        let key = (site.file_path.clone(), site.symbol.clone());
        if seen_writers.insert(key) {
            all_writers.push(site);
        }
    }

    let writer_count = all_writers.len();
    let writers_capped = all_writers.len() > limit;
    all_writers.truncate(limit);

    let shown = all_writers.len();
    let total = writer_count.saturating_add(resp.hidden as usize);
    let hidden = total.saturating_sub(shown);
    let accounting_truncated = resp.access_accounting.as_ref().is_some_and(|a| a.truncated);
    let truncated = resp.truncated || accounting_truncated || writers_capped;
    let accounting_unrecorded = resp.access_accounting.as_ref().map_or(0, |a| a.unrecorded);
    let unresolved_namesakes = resp
        .unresolved_namesakes
        .as_ref()
        .map_or(0, |ns| ns.sites.len().saturating_add(ns.sites_omitted));
    let unrecorded_sites = accounting_unrecorded.saturating_add(unresolved_namesakes);
    let walk_incomplete = walk_incomplete_reason.is_some();

    Ok(WritersReport {
        target: target.to_string(),
        resolution,
        writers: all_writers,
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

fn emit_access_text(report: &AccessReport) {
    outln!(
        "access {}: {} read(s), {} write(s), {} read_write(s), {} unrecorded, {} writer(s)",
        report.target,
        report.read_count,
        report.write_count,
        report.read_write_count,
        report.unrecorded_count,
        report.writer_count
    );
    for site in &report.writes {
        outln!("  write       {}  {}", site.file_path, site.symbol);
    }
    for site in &report.read_writes {
        outln!("  read_write  {}  {}", site.file_path, site.symbol);
    }
    for site in &report.reads {
        outln!("  read        {}  {}", site.file_path, site.symbol);
    }
    for site in &report.unrecorded {
        outln!("  unrecorded  {}  {}", site.file_path, site.symbol);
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
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    use devmap_analyze::AnalysisSummary;
    use devmap_extract::extract_file;
    use devmap_extract::model::{
        AccessMode as ExtractAccessMode, EdgeKind, ExtractedReference, ReferenceKind, Span,
    };
    use devmap_resolve::model::{Resolution, ResolutionResult, ResolvedEdge};
    use devmap_store::Store;

    use super::{compute_access, compute_writers};
    use crate::output::ReadStore;

    fn make_ref(
        name: &str,
        enclosing: &str,
        access_mode: Option<ExtractAccessMode>,
        line: usize,
    ) -> ExtractedReference {
        ExtractedReference {
            name: name.to_string(),
            kind: ReferenceKind::Name,
            span: Span {
                start_byte: line * 10,
                end_byte: line * 10 + name.len(),
            },
            enclosing_symbol: Some(enclosing.to_string()),
            assigned_to: None,
            receiver_expr: Some("state".to_string()),
            access_mode,
        }
    }

    fn make_edge(
        source_file: &str,
        source_symbol: &str,
        edge_kind: EdgeKind,
        access_mode: Option<devmap_resolve::model::AccessMode>,
    ) -> ResolvedEdge {
        let mut edge = ResolvedEdge::resolved(
            source_file.to_string(),
            "src/state.rs".to_string(),
            source_symbol.to_string(),
            "src/state.rs::State.count".to_string(),
            edge_kind,
            Arc::new(Resolution::SameFile {
                target_symbol: "src/state.rs::State.count".to_string(),
                target_file: "src/state.rs".to_string(),
            }),
            None,
        );
        edge.access_mode = access_mode;
        edge
    }

    #[test]
    fn access_and_writers_partition_persisted_modes_and_never_label_calls_or_unrecorded_as_read() {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("devmap-cli-access-test-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let db = dir.join("devmap.sqlite");
        let store = Store::open(&db).expect("open store");

        let state_ext = extract_file("src/state.rs", "pub struct State { pub count: i32 }\n");
        let mut reader_ext = extract_file("src/reader.rs", "pub fn set_nothing() -> i32 { 1 }\n");
        reader_ext.references = vec![make_ref(
            "count",
            "src/reader.rs::set_nothing",
            Some(ExtractAccessMode::Read),
            1,
        )];
        let mut writer_ext = extract_file("src/writer.rs", "pub fn inspect() {}\n");
        writer_ext.references = vec![make_ref(
            "count",
            "src/writer.rs::inspect",
            Some(ExtractAccessMode::Write),
            1,
        )];
        let mut rw_ext = extract_file("src/rw.rs", "pub fn bump() {}\n");
        rw_ext.references = vec![make_ref(
            "count",
            "src/rw.rs::bump",
            Some(ExtractAccessMode::ReadWrite),
            1,
        )];
        let mut unrec_ext = extract_file("src/unrec.rs", "pub fn legacy() {}\n");
        unrec_ext.references = vec![make_ref("count", "src/unrec.rs::legacy", None, 1)];
        let caller_ext = extract_file("src/caller.rs", "pub fn call_only() {}\n");

        let resolution = ResolutionResult {
            edges: vec![
                make_edge(
                    "src/reader.rs",
                    "src/reader.rs::set_nothing",
                    EdgeKind::References,
                    Some(devmap_resolve::model::AccessMode::Read),
                ),
                make_edge(
                    "src/writer.rs",
                    "src/writer.rs::inspect",
                    EdgeKind::References,
                    Some(devmap_resolve::model::AccessMode::Write),
                ),
                make_edge(
                    "src/rw.rs",
                    "src/rw.rs::bump",
                    EdgeKind::References,
                    Some(devmap_resolve::model::AccessMode::ReadWrite),
                ),
                make_edge(
                    "src/unrec.rs",
                    "src/unrec.rs::legacy",
                    EdgeKind::References,
                    None,
                ),
                make_edge(
                    "src/caller.rs",
                    "src/caller.rs::call_only",
                    EdgeKind::Calls,
                    None,
                ),
                make_edge(
                    "src/caller.rs",
                    "src/caller.rs::call_only",
                    EdgeKind::TaintFlow,
                    None,
                ),
            ],
            unresolved: Vec::new(),
            receiver_types: std::collections::BTreeMap::new(),
            reexport_chains: std::collections::BTreeMap::new(),
        };

        let analysis = AnalysisSummary {
            total_edges: resolution.edges.len(),
            ..Default::default()
        };
        store
            .save_generation(
                &[
                    state_ext, reader_ext, writer_ext, rw_ext, unrec_ext, caller_ext,
                ],
                &resolution,
                &analysis,
            )
            .expect("save generation");

        let read_store = ReadStore::Plain(Box::new(store));
        let access =
            compute_access(&read_store, "src/state.rs::State.count", 2, 2000, 50).expect("access");

        // Even though `set_nothing` has a `set_` prefix, persisted Read must stay Read.
        assert_eq!(access.read_count, 1);
        assert_eq!(access.reads[0].symbol, "src/reader.rs::set_nothing");
        assert_eq!(access.reads[0].access_kind, "read");

        // Even though `inspect` has no mutator prefix, persisted Write must be Write.
        assert_eq!(access.write_count, 1);
        assert_eq!(access.writes[0].symbol, "src/writer.rs::inspect");
        assert_eq!(access.writes[0].access_kind, "write");

        // ReadWrite gets its own bucket.
        assert_eq!(access.read_write_count, 1);
        assert_eq!(access.read_writes[0].symbol, "src/rw.rs::bump");
        assert_eq!(access.read_writes[0].access_kind, "read_write");

        // Unrecorded References stay unrecorded, never folded into reads; Calls/TaintFlow excluded.
        assert_eq!(access.unrecorded_count, 1);
        assert_eq!(access.unrecorded[0].symbol, "src/unrec.rs::legacy");
        assert_eq!(access.unrecorded[0].access_kind, "unrecorded");
        assert_eq!(access.unrecorded_sites, 1);
        assert!(access.walk_incomplete);
        assert!(access.walk_incomplete_reason.is_some());

        // Writers include both write and read_write, never Calls, TaintFlow, read, or unrecorded.
        assert_eq!(access.writer_count, 2);
        let writers = compute_writers(&read_store, "src/state.rs::State.count", 2, 2000, 50)
            .expect("writers");
        assert_eq!(writers.writer_count, 2);
        let writer_syms: Vec<&str> = writers.writers.iter().map(|s| s.symbol.as_str()).collect();
        assert!(writer_syms.contains(&"src/writer.rs::inspect"));
        assert!(writer_syms.contains(&"src/rw.rs::bump"));
        assert!(!writer_syms.contains(&"src/reader.rs::set_nothing"));
        assert!(!writer_syms.contains(&"src/caller.rs::call_only"));
        assert!(!writer_syms.contains(&"src/unrec.rs::legacy"));
        assert_eq!(writers.unrecorded_sites, 1);
        assert!(writers.walk_incomplete);

        let _ = fs::remove_dir_all(&dir);
    }
}
