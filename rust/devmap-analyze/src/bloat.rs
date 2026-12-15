//! Store-backed bloat diagnostics: oversized symbols and god files.
//!
//! Operates purely on symbol spans, `body_nodes` counts, kinds, and export
//! flags already persisted in `payload_nodes` (schema v30) — no re-indexing or
//! schema migration is required.
//!
//! Every report carries explicit denominators (`measured_symbols`,
//! `unmeasured_symbols`, `total_files`, `unmeasured_files`) so a tree whose
//! symbols carry `NULL` `body_nodes` (regex fallback, unparsed files, or kinds
//! without body signatures) never reads as clean.

use std::collections::BTreeMap;

use devmap_extract::model::{Extraction, SymbolKind};
use serde::{Deserialize, Serialize};

/// Default AST `body_nodes` threshold for flagging an oversized symbol.
pub const DEFAULT_MIN_BODY_NODES: u32 = 150;

/// Default byte-span threshold for flagging an oversized symbol (4 KiB).
pub const DEFAULT_MIN_SYMBOL_BYTES: usize = 4_096;

/// Default total symbol count threshold for flagging a god file.
pub const DEFAULT_MIN_FILE_SYMBOLS: usize = 30;

/// Default exported symbol count threshold for flagging a god file.
pub const DEFAULT_MIN_EXPORTED_SYMBOLS: usize = 15;

/// Default cumulative `body_nodes` threshold for flagging a god file.
pub const DEFAULT_MIN_FILE_BODY_NODES: u64 = 1_500;

/// Default cumulative symbol byte-span threshold for flagging a god file (32 KiB).
pub const DEFAULT_MIN_FILE_BYTES: usize = 32_768;

/// Default parameter count threshold for flagging a high-arity callable.
pub const DEFAULT_MIN_PARAM_ARITY: u32 = 6;

/// Default control-flow branch count threshold for flagging a complex body.
pub const DEFAULT_MIN_BRANCH_COUNT: u32 = 15;

/// Default control-flow nesting depth threshold for flagging deep nesting.
pub const DEFAULT_MIN_MAX_NESTING: u32 = 5;

/// One symbol's persisted size, AST complexity, and export metadata.
///
/// Owned rather than borrowed so both live `Extraction` slices and SQLite
/// `payload_nodes` rows produce the exact same input shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolSizeRecord {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
    pub is_exported: bool,
    pub body_nodes: Option<u32>,
    pub line_span: Option<u32>,
    pub param_arity: Option<u32>,
    pub branch_count: Option<u32>,
    pub max_nesting: Option<u32>,
}

impl SymbolSizeRecord {
    /// Byte length of this symbol's span.
    pub fn byte_span(&self) -> usize {
        self.span_end.saturating_sub(self.span_start)
    }
}

/// Lift symbol size records out of extractions, matching the exact fields
/// persisted in `payload_nodes`.
pub fn symbol_sizes_from_extractions(extractions: &[Extraction]) -> Vec<SymbolSizeRecord> {
    let mut records = Vec::new();
    for extraction in extractions {
        for symbol in &extraction.symbols {
            records.push(SymbolSizeRecord {
                file_path: extraction.file_path.clone(),
                symbol_name: symbol.name.clone(),
                qualified_name: symbol.qualified_name.clone(),
                kind: symbol.kind,
                span_start: symbol.span.start_byte,
                span_end: symbol.span.end_byte,
                is_exported: symbol.is_exported,
                body_nodes: symbol.body_signature.map(|sig| sig.nodes),
                line_span: symbol.body_signature.and_then(|sig| sig.line_span),
                param_arity: symbol.body_signature.and_then(|sig| sig.param_arity),
                branch_count: symbol.body_signature.and_then(|sig| sig.branch_count),
                max_nesting: symbol.body_signature.and_then(|sig| sig.max_nesting),
            });
        }
    }
    records
}

/// Configurable thresholds for bloat detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatThresholds {
    pub min_body_nodes: u32,
    pub min_symbol_bytes: usize,
    pub min_file_symbols: usize,
    pub min_exported_symbols: usize,
    pub min_file_body_nodes: u64,
    pub min_file_bytes: usize,
    #[serde(default = "default_min_param_arity")]
    pub min_param_arity: u32,
    #[serde(default = "default_min_branch_count")]
    pub min_branch_count: u32,
    #[serde(default = "default_min_max_nesting")]
    pub min_max_nesting: u32,
}

fn default_min_param_arity() -> u32 {
    DEFAULT_MIN_PARAM_ARITY
}

fn default_min_branch_count() -> u32 {
    DEFAULT_MIN_BRANCH_COUNT
}

fn default_min_max_nesting() -> u32 {
    DEFAULT_MIN_MAX_NESTING
}

impl Default for BloatThresholds {
    fn default() -> Self {
        Self {
            min_body_nodes: DEFAULT_MIN_BODY_NODES,
            min_symbol_bytes: DEFAULT_MIN_SYMBOL_BYTES,
            min_file_symbols: DEFAULT_MIN_FILE_SYMBOLS,
            min_exported_symbols: DEFAULT_MIN_EXPORTED_SYMBOLS,
            min_file_body_nodes: DEFAULT_MIN_FILE_BODY_NODES,
            min_file_bytes: DEFAULT_MIN_FILE_BYTES,
            min_param_arity: DEFAULT_MIN_PARAM_ARITY,
            min_branch_count: DEFAULT_MIN_BRANCH_COUNT,
            min_max_nesting: DEFAULT_MIN_MAX_NESTING,
        }
    }
}

/// A symbol flagged as oversized by `body_nodes` and/or byte span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OversizedSymbol {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
    pub byte_span: usize,
    pub is_exported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_nodes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_span: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub param_arity: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nesting: Option<u32>,
    pub reasons: Vec<String>,
}

/// A callable flagged for having too many declared parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighAritySymbol {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
    pub is_exported: bool,
    pub param_arity: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_span: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_nodes: Option<u32>,
}

/// A symbol flagged for high control-flow branch count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComplexSymbol {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
    pub is_exported: bool,
    pub branch_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nesting: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_span: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_nodes: Option<u32>,
}

/// A symbol flagged for excessive control-flow nesting depth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeepNestingSymbol {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
    pub is_exported: bool,
    pub max_nesting: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_count: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_span: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_nodes: Option<u32>,
}

/// A file flagged as a god file by symbol count, exported count, or cumulative
/// body size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GodFile {
    pub file_path: String,
    pub symbol_count: usize,
    pub exported_symbol_count: usize,
    pub measured_symbols: usize,
    pub unmeasured_symbols: usize,
    pub total_body_nodes: u64,
    pub total_symbol_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_symbol_body_nodes: Option<u32>,
    pub max_symbol_bytes: usize,
    pub reasons: Vec<String>,
}

/// Full deterministic bloat analysis result with explicit measurement
/// denominators.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatSummary {
    pub oversized_symbols: Vec<OversizedSymbol>,
    pub god_files: Vec<GodFile>,
    #[serde(default)]
    pub high_arity: Vec<HighAritySymbol>,
    #[serde(default)]
    pub complex_bodies: Vec<ComplexSymbol>,
    #[serde(default)]
    pub deep_nesting: Vec<DeepNestingSymbol>,
    pub total_symbols: usize,
    pub measured_symbols: usize,
    pub unmeasured_symbols: usize,
    pub total_files: usize,
    pub unmeasured_files: usize,
}

#[derive(Default)]
struct FileAccumulator {
    symbol_count: usize,
    exported_symbol_count: usize,
    measured_symbols: usize,
    unmeasured_symbols: usize,
    total_body_nodes: u64,
    total_symbol_bytes: usize,
    max_symbol_body_nodes: Option<u32>,
    max_symbol_bytes: usize,
}

/// Analyze symbol size records for oversized symbols and god files.
///
/// `unrecognized_symbols` counts persisted rows whose `kind` could not be
/// decoded; they are folded into `total_symbols` and `unmeasured_symbols` so
/// they are never silently dropped from the denominator.
pub fn analyze_bloat(
    records: &[SymbolSizeRecord],
    unrecognized_symbols: usize,
    thresholds: &BloatThresholds,
) -> BloatSummary {
    let mut oversized_symbols = Vec::new();
    let mut high_arity = Vec::new();
    let mut complex_bodies = Vec::new();
    let mut deep_nesting = Vec::new();
    let mut by_file: BTreeMap<&str, FileAccumulator> = BTreeMap::new();
    let mut measured_symbols = 0usize;
    let mut unmeasured_symbols = unrecognized_symbols;

    for record in records {
        let byte_span = record.byte_span();
        if record.body_nodes.is_some() {
            measured_symbols += 1;
        } else {
            unmeasured_symbols += 1;
        }

        let acc = by_file.entry(record.file_path.as_str()).or_default();
        acc.symbol_count += 1;
        if record.is_exported {
            acc.exported_symbol_count += 1;
        }
        if let Some(nodes) = record.body_nodes {
            acc.measured_symbols += 1;
            acc.total_body_nodes = acc.total_body_nodes.saturating_add(u64::from(nodes));
            acc.max_symbol_body_nodes = Some(
                acc.max_symbol_body_nodes
                    .map_or(nodes, |prev| prev.max(nodes)),
            );
        } else {
            acc.unmeasured_symbols += 1;
        }
        acc.total_symbol_bytes = acc.total_symbol_bytes.saturating_add(byte_span);
        acc.max_symbol_bytes = acc.max_symbol_bytes.max(byte_span);

        let mut reasons = Vec::new();
        if let Some(nodes) = record.body_nodes {
            if nodes >= thresholds.min_body_nodes {
                reasons.push(format!(
                    "body_nodes {} >= {}",
                    nodes, thresholds.min_body_nodes
                ));
            }
        }
        if byte_span >= thresholds.min_symbol_bytes {
            reasons.push(format!(
                "byte_span {} >= {}",
                byte_span, thresholds.min_symbol_bytes
            ));
        }
        if !reasons.is_empty() {
            oversized_symbols.push(OversizedSymbol {
                file_path: record.file_path.clone(),
                symbol_name: record.symbol_name.clone(),
                qualified_name: record.qualified_name.clone(),
                kind: record.kind,
                span_start: record.span_start,
                span_end: record.span_end,
                byte_span,
                is_exported: record.is_exported,
                body_nodes: record.body_nodes,
                line_span: record.line_span,
                param_arity: record.param_arity,
                branch_count: record.branch_count,
                max_nesting: record.max_nesting,
                reasons,
            });
        }

        if let Some(arity) = record.param_arity {
            if arity >= thresholds.min_param_arity {
                high_arity.push(HighAritySymbol {
                    file_path: record.file_path.clone(),
                    symbol_name: record.symbol_name.clone(),
                    qualified_name: record.qualified_name.clone(),
                    kind: record.kind,
                    span_start: record.span_start,
                    span_end: record.span_end,
                    is_exported: record.is_exported,
                    param_arity: arity,
                    line_span: record.line_span,
                    body_nodes: record.body_nodes,
                });
            }
        }
        if let Some(branches) = record.branch_count {
            if branches >= thresholds.min_branch_count {
                complex_bodies.push(ComplexSymbol {
                    file_path: record.file_path.clone(),
                    symbol_name: record.symbol_name.clone(),
                    qualified_name: record.qualified_name.clone(),
                    kind: record.kind,
                    span_start: record.span_start,
                    span_end: record.span_end,
                    is_exported: record.is_exported,
                    branch_count: branches,
                    max_nesting: record.max_nesting,
                    line_span: record.line_span,
                    body_nodes: record.body_nodes,
                });
            }
        }
        if let Some(nesting) = record.max_nesting {
            if nesting >= thresholds.min_max_nesting {
                deep_nesting.push(DeepNestingSymbol {
                    file_path: record.file_path.clone(),
                    symbol_name: record.symbol_name.clone(),
                    qualified_name: record.qualified_name.clone(),
                    kind: record.kind,
                    span_start: record.span_start,
                    span_end: record.span_end,
                    is_exported: record.is_exported,
                    max_nesting: nesting,
                    branch_count: record.branch_count,
                    line_span: record.line_span,
                    body_nodes: record.body_nodes,
                });
            }
        }
    }

    high_arity.sort_by(|left, right| {
        right
            .param_arity
            .cmp(&left.param_arity)
            .then_with(|| left.file_path.cmp(&right.file_path))
            .then_with(|| left.span_start.cmp(&right.span_start))
            .then_with(|| left.qualified_name.cmp(&right.qualified_name))
    });
    complex_bodies.sort_by(|left, right| {
        right
            .branch_count
            .cmp(&left.branch_count)
            .then_with(|| left.file_path.cmp(&right.file_path))
            .then_with(|| left.span_start.cmp(&right.span_start))
            .then_with(|| left.qualified_name.cmp(&right.qualified_name))
    });
    deep_nesting.sort_by(|left, right| {
        right
            .max_nesting
            .cmp(&left.max_nesting)
            .then_with(|| left.file_path.cmp(&right.file_path))
            .then_with(|| left.span_start.cmp(&right.span_start))
            .then_with(|| left.qualified_name.cmp(&right.qualified_name))
    });

    // Deterministic ordering: largest body_nodes first, then largest byte_span,
    // then path, span_start, and qualified_name ascending.
    oversized_symbols.sort_by(|left, right| {
        right
            .body_nodes
            .unwrap_or(0)
            .cmp(&left.body_nodes.unwrap_or(0))
            .then_with(|| right.byte_span.cmp(&left.byte_span))
            .then_with(|| left.file_path.cmp(&right.file_path))
            .then_with(|| left.span_start.cmp(&right.span_start))
            .then_with(|| left.qualified_name.cmp(&right.qualified_name))
    });

    let total_files = by_file.len();
    let mut unmeasured_files = 0usize;
    let mut god_files = Vec::new();

    for (file_path, acc) in by_file {
        if acc.measured_symbols == 0 && acc.unmeasured_symbols > 0 {
            unmeasured_files += 1;
        }
        let mut reasons = Vec::new();
        if acc.symbol_count >= thresholds.min_file_symbols {
            reasons.push(format!(
                "symbol_count {} >= {}",
                acc.symbol_count, thresholds.min_file_symbols
            ));
        }
        if acc.exported_symbol_count >= thresholds.min_exported_symbols {
            reasons.push(format!(
                "exported_symbol_count {} >= {}",
                acc.exported_symbol_count, thresholds.min_exported_symbols
            ));
        }
        if acc.total_body_nodes >= thresholds.min_file_body_nodes {
            reasons.push(format!(
                "total_body_nodes {} >= {}",
                acc.total_body_nodes, thresholds.min_file_body_nodes
            ));
        }
        if acc.total_symbol_bytes >= thresholds.min_file_bytes {
            reasons.push(format!(
                "total_symbol_bytes {} >= {}",
                acc.total_symbol_bytes, thresholds.min_file_bytes
            ));
        }
        if !reasons.is_empty() {
            god_files.push(GodFile {
                file_path: file_path.to_string(),
                symbol_count: acc.symbol_count,
                exported_symbol_count: acc.exported_symbol_count,
                measured_symbols: acc.measured_symbols,
                unmeasured_symbols: acc.unmeasured_symbols,
                total_body_nodes: acc.total_body_nodes,
                total_symbol_bytes: acc.total_symbol_bytes,
                max_symbol_body_nodes: acc.max_symbol_body_nodes,
                max_symbol_bytes: acc.max_symbol_bytes,
                reasons,
            });
        }
    }

    // Deterministic ordering: cumulative body_nodes desc, cumulative bytes desc,
    // symbol count desc, exported count desc, file_path asc.
    god_files.sort_by(|left, right| {
        right
            .total_body_nodes
            .cmp(&left.total_body_nodes)
            .then_with(|| right.total_symbol_bytes.cmp(&left.total_symbol_bytes))
            .then_with(|| right.symbol_count.cmp(&left.symbol_count))
            .then_with(|| right.exported_symbol_count.cmp(&left.exported_symbol_count))
            .then_with(|| left.file_path.cmp(&right.file_path))
    });

    BloatSummary {
        oversized_symbols,
        god_files,
        high_arity,
        complex_bodies,
        deep_nesting,
        total_symbols: records.len().saturating_add(unrecognized_symbols),
        measured_symbols,
        unmeasured_symbols,
        total_files,
        unmeasured_files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        file: &str,
        name: &str,
        span_start: usize,
        span_end: usize,
        is_exported: bool,
        body_nodes: Option<u32>,
    ) -> SymbolSizeRecord {
        SymbolSizeRecord {
            file_path: file.to_string(),
            symbol_name: name.to_string(),
            qualified_name: format!("{file}::{name}"),
            kind: SymbolKind::Function,
            span_start,
            span_end,
            is_exported,
            body_nodes,
            line_span: None,
            param_arity: None,
            branch_count: None,
            max_nesting: None,
        }
    }

    #[test]
    fn flags_oversized_symbols_by_body_nodes_and_byte_span() {
        let records = vec![
            record("src/small.rs", "tiny", 0, 100, false, Some(20)),
            record("src/big.rs", "by_nodes", 0, 1000, true, Some(220)),
            record("src/big.rs", "by_bytes", 1100, 6200, false, None),
            record("src/big.rs", "both", 7000, 14000, true, Some(300)),
        ];
        let summary = analyze_bloat(&records, 0, &BloatThresholds::default());
        assert_eq!(summary.total_symbols, 4);
        assert_eq!(summary.measured_symbols, 3);
        assert_eq!(summary.unmeasured_symbols, 1);
        assert_eq!(summary.oversized_symbols.len(), 3);
        // Ranked by body_nodes desc, then byte_span desc.
        assert_eq!(summary.oversized_symbols[0].symbol_name, "both");
        assert_eq!(summary.oversized_symbols[0].reasons.len(), 2);
        assert_eq!(summary.oversized_symbols[1].symbol_name, "by_nodes");
        assert_eq!(summary.oversized_symbols[1].reasons.len(), 1);
        assert_eq!(summary.oversized_symbols[2].symbol_name, "by_bytes");
        assert_eq!(summary.oversized_symbols[2].body_nodes, None);
        assert_eq!(summary.oversized_symbols[2].byte_span, 5100);
    }

    #[test]
    fn flags_god_files_and_tracks_unmeasured_denominators() {
        let mut records = Vec::new();
        // File with 16 exported symbols (triggers exported threshold = 15)
        for i in 0..16 {
            records.push(record(
                "src/exports.ts",
                &format!("fn_{i}"),
                i * 100,
                i * 100 + 80,
                true,
                Some(30),
            ));
        }
        // File with high cumulative body_nodes
        records.push(record("src/huge.py", "a", 0, 5000, false, Some(900)));
        records.push(record("src/huge.py", "b", 5000, 10000, false, Some(800)));
        // Unmeasured file (NULL body_nodes on every symbol)
        records.push(record("src/unmeasured.txt", "u1", 0, 50, false, None));

        let summary = analyze_bloat(&records, 2, &BloatThresholds::default());
        assert_eq!(summary.total_files, 3);
        assert_eq!(summary.unmeasured_files, 1);
        assert_eq!(summary.measured_symbols, 18);
        assert_eq!(summary.unmeasured_symbols, 3); // 1 NULL + 2 unrecognized
        assert_eq!(summary.total_symbols, 21);
        assert_eq!(summary.god_files.len(), 2);
        // src/huge.py has 1700 total_body_nodes > src/exports.ts's 480
        assert_eq!(summary.god_files[0].file_path, "src/huge.py");
        assert_eq!(summary.god_files[0].total_body_nodes, 1700);
        assert_eq!(summary.god_files[1].file_path, "src/exports.ts");
        assert_eq!(summary.god_files[1].exported_symbol_count, 16);
    }

    #[test]
    fn ties_are_broken_deterministically() {
        let records = vec![
            record("src/b.rs", "f", 0, 5000, false, Some(200)),
            record("src/a.rs", "f", 0, 5000, false, Some(200)),
        ];
        let summary = analyze_bloat(&records, 0, &BloatThresholds::default());
        let paths: Vec<&str> = summary
            .oversized_symbols
            .iter()
            .map(|s| s.file_path.as_str())
            .collect();
        assert_eq!(paths, vec!["src/a.rs", "src/b.rs"]);
    }
}
