use std::collections::HashSet;

use devmap_extract::model::{AccessMode, EdgeKind};
use devmap_query::access::hydration_truncation_reason;
use devmap_query::{AccessQueryOptions, DEFAULT_HYDRATION_FILE_BUDGET};

use crate::cli::Cli;
use crate::output::{emit_store_answer, open_for_read, ReadStore};

#[derive(clap::Args)]
#[group(id = "Access")]
pub(crate) struct Args {
    /// Symbol, field, or repository-relative file path to analyze read/write provenance for.
    pub(crate) target: String,
    /// Maximum traversal depth (retained for CLI compatibility).
    #[arg(long, default_value_t = 2)]
    pub(crate) depth: usize,
    /// Maximum token budget (retained for CLI compatibility).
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
    pub(crate) hydrated_files: usize,
    pub(crate) truncated_files: usize,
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
            "hydrated_files": self.hydrated_files,
            "truncated_files": self.truncated_files,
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
    pub(crate) hydrated_files: usize,
    pub(crate) truncated_files: usize,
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
            "hydrated_files": self.hydrated_files,
            "truncated_files": self.truncated_files,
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
    let report = compute_access(&store, &args.target, args.limit)?;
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
    limit: usize,
) -> anyhow::Result<AccessReport> {
    compute_access_with_budget(store, target, limit, DEFAULT_HYDRATION_FILE_BUDGET)
}

pub(crate) fn compute_access_with_budget(
    store: &ReadStore,
    target: &str,
    limit: usize,
    max_hydrated_files: usize,
) -> anyhow::Result<AccessReport> {
    let base_store = match store {
        ReadStore::Plain(s) => s.as_ref(),
        ReadStore::Stacked(stacked) => stacked.base_store(),
    };
    if base_store.latest_generation_id()?.is_none() {
        let reason = "index has not been built yet; run `devmap build` first".to_string();
        return Ok(AccessReport {
            target: target.to_string(),
            resolution: "Unavailable".to_string(),
            reads: Vec::new(),
            writes: Vec::new(),
            read_writes: Vec::new(),
            unrecorded: Vec::new(),
            writers: Vec::new(),
            read_count: 0,
            write_count: 0,
            read_write_count: 0,
            unrecorded_count: 0,
            writer_count: 0,
            hydrated_files: 0,
            truncated_files: 0,
            shown: 0,
            total: 0,
            hidden: 0,
            truncated: false,
            walk_incomplete: true,
            walk_incomplete_reason: Some(reason),
            unrecorded_sites: 0,
            tokens_used: 0,
        });
    }

    let engine = store.engine();
    let options = AccessQueryOptions {
        min_confidence: 0.0,
        max_hydrated_files,
        mode_filter: None,
    };
    let hydrated = engine.field_accessors(target, options)?;

    let mut walk_incomplete_reason =
        hydration_truncation_reason(hydrated.truncated_files, max_hydrated_files);
    if hydrated.unrecorded_sites > 0 {
        let unrecorded_note = format!(
            "{} reference site(s) have unrecorded access_mode and were not classified as reads \
             or writes",
            hydrated.unrecorded_sites
        );
        walk_incomplete_reason =
            devmap_analyze::combine_reasons(walk_incomplete_reason, Some(unrecorded_note));
    }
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

    for edge in hydrated.edges {
        let access_kind = match edge.access_mode {
            Some(AccessMode::Read) => "read",
            Some(AccessMode::Write) => "write",
            Some(AccessMode::ReadWrite) => "read_write",
            None => "unrecorded",
        };
        let site = AccessSite {
            file_path: edge.source_file,
            symbol: edge.source_symbol,
            target_file: edge.target_file,
            target_symbol: edge.target_symbol,
            edge_kind: EdgeKind::References,
            access_kind,
            confidence: edge.confidence,
        };
        match edge.access_mode {
            Some(AccessMode::Read) => all_reads.push(site),
            Some(AccessMode::Write) => {
                let key = (site.file_path.clone(), site.symbol.clone());
                if seen_writers.insert(key) {
                    all_writers.push(site.clone());
                }
                all_writes.push(site);
            }
            Some(AccessMode::ReadWrite) => {
                let key = (site.file_path.clone(), site.symbol.clone());
                if seen_writers.insert(key) {
                    all_writers.push(site.clone());
                }
                all_read_writes.push(site);
            }
            None => all_unrecorded.push(site),
        }
    }

    let read_count = all_reads.len();
    let write_count = all_writes.len();
    let read_write_count = all_read_writes.len();
    let unrecorded_count = all_unrecorded.len();
    let writer_count = all_writers.len();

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
        .saturating_add(unrecorded_count);
    let hidden = total.saturating_sub(shown);
    let truncated = hydrated.truncated
        || reads_capped
        || writes_capped
        || read_writes_capped
        || unrecorded_capped
        || writers_capped;
    let walk_incomplete = walk_incomplete_reason.is_some();
    let tokens_used = u32::try_from(shown)
        .unwrap_or(u32::MAX)
        .saturating_mul(devmap_query::engine::EDGE_TOKENS);

    Ok(AccessReport {
        target: target.to_string(),
        resolution: "Available".to_string(),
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
        hydrated_files: hydrated.hydrated_files,
        truncated_files: hydrated.truncated_files,
        shown,
        total,
        hidden,
        truncated,
        walk_incomplete,
        walk_incomplete_reason,
        unrecorded_sites: hydrated.unrecorded_sites,
        tokens_used,
    })
}

pub(crate) fn compute_writers(
    store: &ReadStore,
    target: &str,
    limit: usize,
) -> anyhow::Result<WritersReport> {
    compute_writers_with_budget(store, target, limit, DEFAULT_HYDRATION_FILE_BUDGET)
}

pub(crate) fn compute_writers_with_budget(
    store: &ReadStore,
    target: &str,
    limit: usize,
    max_hydrated_files: usize,
) -> anyhow::Result<WritersReport> {
    let access = compute_access_with_budget(store, target, limit, max_hydrated_files)?;
    let shown = access.writers.len();
    let total = access.writer_count;
    let hidden = total.saturating_sub(shown);
    let truncated = access.truncated_files > 0 || hidden > 0;
    let tokens_used = u32::try_from(shown)
        .unwrap_or(u32::MAX)
        .saturating_mul(devmap_query::engine::EDGE_TOKENS);
    Ok(WritersReport {
        target: access.target,
        resolution: access.resolution,
        writers: access.writers,
        writer_count: access.writer_count,
        hydrated_files: access.hydrated_files,
        truncated_files: access.truncated_files,
        shown,
        total,
        hidden,
        truncated,
        walk_incomplete: access.walk_incomplete,
        walk_incomplete_reason: access.walk_incomplete_reason,
        unrecorded_sites: access.unrecorded_sites,
        tokens_used,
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
    if report.truncated_files > 0 {
        outln!(
            "  hydration: hydrated {} file(s), skipped {} file(s)",
            report.hydrated_files,
            report.truncated_files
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
    use std::sync::Arc;

    use devmap_analyze::AnalysisSummary;
    use devmap_extract::extract_file;
    use devmap_extract::model::{AccessMode, EdgeKind, ExtractedReference, ReferenceKind, Span};
    use devmap_resolve::model::{Resolution, ResolutionResult, ResolvedEdge};
    use devmap_store::Store;

    use super::{
        compute_access, compute_access_with_budget, compute_writers, compute_writers_with_budget,
    };
    use crate::output::ReadStore;

    fn make_edge(
        source_file: &str,
        target_file: &str,
        source_symbol: &str,
        target_symbol: &str,
        edge_kind: EdgeKind,
    ) -> ResolvedEdge {
        ResolvedEdge::resolved(
            source_file.to_string(),
            target_file.to_string(),
            source_symbol.to_string(),
            target_symbol.to_string(),
            edge_kind,
            Arc::new(Resolution::SameFile {
                target_symbol: target_symbol.to_string(),
                target_file: target_file.to_string(),
            }),
            None,
        )
    }

    #[test]
    fn cli_access_and_writers_hydrate_rust_go_ts_and_python_fixtures() {
        let fixtures = [
            (
                "src/state.rs",
                r#"
struct Counter { count: i32 }
impl Counter {
    fn read_only(&self) -> i32 { self.count }
    fn set_nothing(&self) -> i32 { self.count }
    fn reset(&mut self) { self.count = 0; }
    fn bump(&mut self) { self.count += 1; }
}
"#,
                "src/state.rs::Counter.count",
                "src/state.rs::Counter.read_only",
                "src/state.rs::Counter.set_nothing",
                "src/state.rs::Counter.reset",
                "src/state.rs::Counter.bump",
            ),
            (
                "state.go",
                r#"
package state
type Counter struct { count int }
func (c *Counter) ReadOnly() int { return c.count }
func (c *Counter) SetNothing() int { return c.count }
func (c *Counter) Reset() { c.count = 0 }
func (c *Counter) Bump() { c.count = c.count + 1 }
"#,
                "state.go::Counter.count",
                "state.go::Counter.ReadOnly",
                "state.go::Counter.SetNothing",
                "state.go::Counter.Reset",
                "state.go::Counter.Bump",
            ),
            (
                "state.ts",
                r#"
class Counter {
    count: number = 0;
    readOnly(): number { return this.count; }
    setNothing(): number { return this.count; }
    reset() { this.count = 0; }
    bump() { this.count += 1; }
}
"#,
                "state.ts::Counter.count",
                "state.ts::Counter.readOnly",
                "state.ts::Counter.setNothing",
                "state.ts::Counter.reset",
                "state.ts::Counter.bump",
            ),
            (
                "state.py",
                r#"
class Counter:
    def read_only(self):
        return self.count
    def set_nothing(self):
        return self.count
    def reset(self):
        self.count = 0
    def bump(self):
        self.count += 1
"#,
                "state.py::Counter.count",
                "state.py::Counter.read_only",
                "state.py::Counter.set_nothing",
                "state.py::Counter.reset",
                "state.py::Counter.bump",
            ),
        ];

        for (path, src, target, reader, mutator_named_reader, writer, read_writer) in fixtures {
            let ext = extract_file(path, src);
            let resolution = ResolutionResult {
                edges: vec![
                    make_edge(path, path, reader, target, EdgeKind::References),
                    make_edge(
                        path,
                        path,
                        mutator_named_reader,
                        target,
                        EdgeKind::References,
                    ),
                    make_edge(path, path, writer, target, EdgeKind::References),
                    make_edge(path, path, read_writer, target, EdgeKind::References),
                    // Non-reference edges must never be classified as reads or writes.
                    make_edge(path, path, reader, target, EdgeKind::Calls),
                    make_edge(path, path, writer, target, EdgeKind::Imports),
                ],
                unresolved: Vec::new(),
                receiver_types: Default::default(),
                reexport_chains: Default::default(),
            };
            let analysis = AnalysisSummary {
                total_files: 1,
                total_edges: resolution.edges.len(),
                ..Default::default()
            };
            let store = Store::open_in_memory().unwrap();
            store
                .save_generation(&[ext], &resolution, &analysis)
                .unwrap();
            let read_store = ReadStore::Plain(Box::new(store));

            let access = compute_access(&read_store, target, 50).unwrap();
            assert_eq!(access.resolution, "Available", "fixture {path}");
            assert_eq!(access.read_count, 2, "fixture {path}: {access:?}");
            assert_eq!(access.write_count, 1, "fixture {path}: {access:?}");
            assert_eq!(access.read_write_count, 1, "fixture {path}: {access:?}");
            assert_eq!(access.unrecorded_count, 0, "fixture {path}: {access:?}");
            assert_eq!(access.writer_count, 2, "fixture {path}: {access:?}");
            assert_eq!(access.hydrated_files, 1, "fixture {path}");
            assert_eq!(access.truncated_files, 0, "fixture {path}");
            assert!(!access.walk_incomplete, "fixture {path}");
            assert!(
                access
                    .reads
                    .iter()
                    .any(|s| s.symbol == mutator_named_reader && s.access_kind == "read"),
                "mutator-prefixed reader must stay read (no name heuristic) in {path}"
            );
            assert!(
                access
                    .writes
                    .iter()
                    .any(|s| s.symbol == writer && s.access_kind == "write"),
                "expected write site in {path}"
            );
            assert!(
                access
                    .read_writes
                    .iter()
                    .any(|s| s.symbol == read_writer && s.access_kind == "read_write"),
                "expected read_write site in {path}"
            );

            let writers = compute_writers(&read_store, target, 50).unwrap();
            assert_eq!(writers.writer_count, 2, "fixture {path}");
            assert!(writers
                .writers
                .iter()
                .any(|s| s.symbol == writer && s.access_kind == "write"));
            assert!(writers
                .writers
                .iter()
                .any(|s| s.symbol == read_writer && s.access_kind == "read_write"));
            assert!(
                !writers
                    .writers
                    .iter()
                    .any(|s| s.symbol == mutator_named_reader),
                "mutator-prefixed reader must not appear in writers in {path}"
            );
        }
    }

    #[test]
    fn cli_access_and_writers_keep_unrecorded_separate_and_surface_budget_truncation() {
        let mut ext1 = extract_file("src/a.rs", "");
        ext1.references = vec![ExtractedReference {
            name: "count".to_string(),
            kind: ReferenceKind::Name,
            span: Span {
                start_byte: 1,
                end_byte: 6,
            },
            enclosing_symbol: Some("src/a.rs::legacy_reader".to_string()),
            assigned_to: None,
            receiver_expr: Some("s".to_string()),
            access_mode: None,
        }];
        let mut ext2 = extract_file("src/b.rs", "");
        ext2.references = vec![ExtractedReference {
            name: "count".to_string(),
            kind: ReferenceKind::Name,
            span: Span {
                start_byte: 1,
                end_byte: 6,
            },
            enclosing_symbol: Some("src/b.rs::writer".to_string()),
            assigned_to: None,
            receiver_expr: Some("s".to_string()),
            access_mode: Some(AccessMode::Write),
        }];

        let resolution = ResolutionResult {
            edges: vec![
                make_edge(
                    "src/a.rs",
                    "src/state.rs",
                    "src/a.rs::legacy_reader",
                    "src/state.rs::State.count",
                    EdgeKind::References,
                ),
                make_edge(
                    "src/b.rs",
                    "src/state.rs",
                    "src/b.rs::writer",
                    "src/state.rs::State.count",
                    EdgeKind::References,
                ),
                make_edge(
                    "src/c.rs",
                    "src/state.rs",
                    "src/c.rs::caller",
                    "src/state.rs::State.count",
                    EdgeKind::Calls,
                ),
            ],
            unresolved: Vec::new(),
            receiver_types: Default::default(),
            reexport_chains: Default::default(),
        };
        let analysis = AnalysisSummary {
            total_files: 2,
            total_edges: resolution.edges.len(),
            ..Default::default()
        };
        let store = Store::open_in_memory().unwrap();
        store
            .save_generation(&[ext1, ext2], &resolution, &analysis)
            .unwrap();
        let read_store = ReadStore::Plain(Box::new(store));

        // Budget of 1 file: src/a.rs is hydrated (unrecorded), src/b.rs is skipped (truncated + unrecorded).
        let access =
            compute_access_with_budget(&read_store, "src/state.rs::State.count", 50, 1).unwrap();
        assert_eq!(
            access.read_count, 0,
            "unrecorded and Calls must never be read"
        );
        assert_eq!(access.write_count, 0);
        assert_eq!(access.read_write_count, 0);
        assert_eq!(access.unrecorded_count, 2);
        assert_eq!(access.unrecorded_sites, 2);
        assert_eq!(access.hydrated_files, 1);
        assert_eq!(access.truncated_files, 1);
        assert!(access.truncated);
        assert!(access.walk_incomplete);
        let reason = access.walk_incomplete_reason.as_deref().unwrap();
        assert!(reason.contains("hydration budget"), "{reason}");
        assert!(reason.contains("unrecorded"), "{reason}");

        let access_json = access.to_json();
        assert_eq!(access_json["hydrated_files"], 1);
        assert_eq!(access_json["truncated_files"], 1);
        assert_eq!(access_json["unrecorded_sites"], 2);
        assert_eq!(access_json["unrecorded"].as_array().unwrap().len(), 2);

        let writers =
            compute_writers_with_budget(&read_store, "src/state.rs::State.count", 50, 1).unwrap();
        assert_eq!(writers.writer_count, 0);
        assert_eq!(writers.hydrated_files, 1);
        assert_eq!(writers.truncated_files, 1);
        assert_eq!(writers.unrecorded_sites, 2);
        assert!(writers.truncated);
        assert!(writers.walk_incomplete);
        let writers_json = writers.to_json();
        assert_eq!(writers_json["hydrated_files"], 1);
        assert_eq!(writers_json["truncated_files"], 1);
        assert_eq!(writers_json["unrecorded_sites"], 2);
    }
}
