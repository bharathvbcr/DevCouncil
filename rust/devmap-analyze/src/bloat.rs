//! Structural bloat and complexity diagnostics over symbol AST metrics.
//!
//! Pure function of [`SymbolMetricsRow`] slices handed in by the store or
//! stacked worktree overlay. Ranks five independent bloat surfaces with
//! deterministic tie-breakers:
//!
//! 1. Oversized symbols (`line_span >= min_symbol_lines` or `body_nodes >= min_symbol_nodes`)
//! 2. God files (`symbol_count >= min_file_symbols` or `total_line_span >= min_file_lines`)
//! 3. High-arity callables (`param_arity >= min_arity`)
//! 4. High-complexity bodies (`branch_count >= min_branches`)
//! 5. Deeply nested bodies (`max_nesting >= min_nesting`)
//!
//! Carries `measured_symbols` and `unmeasured_symbols` explicitly so a store
//! that has not yet been re-extracted under schema v31 / extract-v110 never
//! reports "clean" for rows that were never measured.

use std::collections::BTreeMap;

use devmap_extract::model::SymbolKind;
use serde::{Deserialize, Serialize};

use crate::clones::path_is_under;

/// Default line-span threshold for flagging an oversized symbol.
pub const DEFAULT_MIN_SYMBOL_LINES: u32 = 80;
/// Default AST node-count threshold for flagging an oversized symbol.
pub const DEFAULT_MIN_SYMBOL_NODES: u32 = 400;
/// Default parameter-arity threshold for flagging a high-arity function/method.
pub const DEFAULT_MIN_ARITY: u32 = 6;
/// Default branch-count threshold for flagging a high-complexity body.
pub const DEFAULT_MIN_BRANCHES: u32 = 10;
/// Default maximum nesting-depth threshold for flagging a deeply nested body.
pub const DEFAULT_MIN_NESTING: u32 = 4;
/// Default symbol-count threshold for flagging a god file.
pub const DEFAULT_MIN_FILE_SYMBOLS: u32 = 30;
/// Default cumulative symbol line-span threshold for flagging a god file.
pub const DEFAULT_MIN_FILE_LINES: u32 = 500;

/// One persisted symbol row with its optional AST size and complexity metrics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolMetricsRow {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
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
}

/// Configurable thresholds for bloat and complexity diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatThresholds {
    pub min_symbol_lines: u32,
    pub min_symbol_nodes: u32,
    pub min_arity: u32,
    pub min_branches: u32,
    pub min_nesting: u32,
    pub min_file_symbols: u32,
    pub min_file_lines: u32,
}

impl Default for BloatThresholds {
    fn default() -> Self {
        Self {
            min_symbol_lines: DEFAULT_MIN_SYMBOL_LINES,
            min_symbol_nodes: DEFAULT_MIN_SYMBOL_NODES,
            min_arity: DEFAULT_MIN_ARITY,
            min_branches: DEFAULT_MIN_BRANCHES,
            min_nesting: DEFAULT_MIN_NESTING,
            min_file_symbols: DEFAULT_MIN_FILE_SYMBOLS,
            min_file_lines: DEFAULT_MIN_FILE_LINES,
        }
    }
}

/// Which diagnostic threshold(s) a symbol finding tripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BloatCategory {
    OversizedSymbol,
    GodFile,
    HighArity,
    HighComplexity,
    DeepNesting,
}

/// One symbol flagged by a size, arity, complexity, or nesting threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SymbolBloatFinding {
    pub file_path: String,
    pub symbol_name: String,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub span_start: usize,
    pub span_end: usize,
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
    pub reasons: Vec<BloatCategory>,
}

/// One file flagged as a god file by symbol density or cumulative body size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GodFileFinding {
    pub file_path: String,
    pub symbol_count: u32,
    pub measured_symbols: u32,
    pub total_body_nodes: u32,
    pub total_line_span: u32,
    pub max_symbol_lines: u32,
    pub max_branch_count: u32,
    pub max_nesting: u32,
}

/// Complete ranked bloat and complexity summary over a generation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatSummary {
    pub oversized_symbols: Vec<SymbolBloatFinding>,
    pub god_files: Vec<GodFileFinding>,
    pub high_arity: Vec<SymbolBloatFinding>,
    pub high_complexity: Vec<SymbolBloatFinding>,
    pub deep_nesting: Vec<SymbolBloatFinding>,
    pub measured_symbols: usize,
    pub unmeasured_symbols: usize,
}

#[derive(Default)]
struct FileAccumulator {
    symbol_count: u32,
    measured_symbols: u32,
    total_body_nodes: u32,
    total_line_span: u32,
    max_symbol_lines: u32,
    max_branch_count: u32,
    max_nesting: u32,
}

fn to_finding(row: &SymbolMetricsRow, reasons: Vec<BloatCategory>) -> SymbolBloatFinding {
    SymbolBloatFinding {
        file_path: row.file_path.clone(),
        symbol_name: row.symbol_name.clone(),
        qualified_name: row.qualified_name.clone(),
        kind: row.kind,
        span_start: row.span_start,
        span_end: row.span_end,
        body_nodes: row.body_nodes,
        line_span: row.line_span,
        param_arity: row.param_arity,
        branch_count: row.branch_count,
        max_nesting: row.max_nesting,
        reasons,
    }
}

/// Score and rank bloat and complexity findings deterministically.
///
/// When `under` is `Some(scope)`, only rows whose `file_path` lies under
/// `scope` (by [`path_is_under`]) are evaluated, and `measured_symbols` /
/// `unmeasured_symbols` reflect the scoped population (for unscoped calls,
/// `unmeasured_symbols` is preserved verbatim from the store, including any
/// rows with unknown persisted kinds).
pub fn analyze_bloat(
    rows: &[SymbolMetricsRow],
    store_unmeasured_symbols: usize,
    thresholds: &BloatThresholds,
    under: Option<&str>,
) -> BloatSummary {
    let mut oversized_symbols = Vec::new();
    let mut high_arity = Vec::new();
    let mut high_complexity = Vec::new();
    let mut deep_nesting = Vec::new();
    let mut files: BTreeMap<&str, FileAccumulator> = BTreeMap::new();
    let mut measured_symbols = 0usize;
    let mut scoped_unmeasured = 0usize;

    for row in rows {
        if let Some(scope) = under {
            if !path_is_under(&row.file_path, scope) {
                continue;
            }
        }
        let acc = files.entry(row.file_path.as_str()).or_default();
        acc.symbol_count = acc.symbol_count.saturating_add(1);

        let is_measured = row.line_span.is_some();
        if is_measured {
            measured_symbols += 1;
            acc.measured_symbols = acc.measured_symbols.saturating_add(1);
        } else {
            scoped_unmeasured += 1;
        }

        if let Some(nodes) = row.body_nodes {
            acc.total_body_nodes = acc.total_body_nodes.saturating_add(nodes);
        }
        if let Some(lines) = row.line_span {
            acc.total_line_span = acc.total_line_span.saturating_add(lines);
            acc.max_symbol_lines = acc.max_symbol_lines.max(lines);
        }
        if let Some(branches) = row.branch_count {
            acc.max_branch_count = acc.max_branch_count.max(branches);
        }
        if let Some(nesting) = row.max_nesting {
            acc.max_nesting = acc.max_nesting.max(nesting);
        }

        let mut reasons = Vec::new();
        let is_oversized = row
            .line_span
            .is_some_and(|l| l >= thresholds.min_symbol_lines)
            || row
                .body_nodes
                .is_some_and(|n| n >= thresholds.min_symbol_nodes);
        if is_oversized {
            reasons.push(BloatCategory::OversizedSymbol);
        }
        let is_high_arity = row.param_arity.is_some_and(|a| a >= thresholds.min_arity);
        if is_high_arity {
            reasons.push(BloatCategory::HighArity);
        }
        let is_high_complexity = row
            .branch_count
            .is_some_and(|b| b >= thresholds.min_branches);
        if is_high_complexity {
            reasons.push(BloatCategory::HighComplexity);
        }
        let is_deep_nesting = row.max_nesting.is_some_and(|d| d >= thresholds.min_nesting);
        if is_deep_nesting {
            reasons.push(BloatCategory::DeepNesting);
        }

        if is_oversized {
            oversized_symbols.push(to_finding(row, reasons.clone()));
        }
        if is_high_arity {
            high_arity.push(to_finding(row, reasons.clone()));
        }
        if is_high_complexity {
            high_complexity.push(to_finding(row, reasons.clone()));
        }
        if is_deep_nesting {
            deep_nesting.push(to_finding(row, reasons));
        }
    }

    let mut god_files: Vec<GodFileFinding> = files
        .into_iter()
        .filter(|(_, acc)| {
            acc.symbol_count >= thresholds.min_file_symbols
                || acc.total_line_span >= thresholds.min_file_lines
        })
        .map(|(path, acc)| GodFileFinding {
            file_path: path.to_string(),
            symbol_count: acc.symbol_count,
            measured_symbols: acc.measured_symbols,
            total_body_nodes: acc.total_body_nodes,
            total_line_span: acc.total_line_span,
            max_symbol_lines: acc.max_symbol_lines,
            max_branch_count: acc.max_branch_count,
            max_nesting: acc.max_nesting,
        })
        .collect();

    // Deterministic rankings with explicit tie-breakers (R4).
    oversized_symbols.sort_by(|a, b| {
        b.line_span
            .unwrap_or(0)
            .cmp(&a.line_span.unwrap_or(0))
            .then_with(|| b.body_nodes.unwrap_or(0).cmp(&a.body_nodes.unwrap_or(0)))
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a.span_start.cmp(&b.span_start))
    });

    god_files.sort_by(|a, b| {
        b.total_line_span
            .cmp(&a.total_line_span)
            .then_with(|| b.total_body_nodes.cmp(&a.total_body_nodes))
            .then_with(|| b.symbol_count.cmp(&a.symbol_count))
            .then_with(|| a.file_path.cmp(&b.file_path))
    });

    high_arity.sort_by(|a, b| {
        b.param_arity
            .unwrap_or(0)
            .cmp(&a.param_arity.unwrap_or(0))
            .then_with(|| b.line_span.unwrap_or(0).cmp(&a.line_span.unwrap_or(0)))
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a.span_start.cmp(&b.span_start))
    });

    high_complexity.sort_by(|a, b| {
        b.branch_count
            .unwrap_or(0)
            .cmp(&a.branch_count.unwrap_or(0))
            .then_with(|| b.max_nesting.unwrap_or(0).cmp(&a.max_nesting.unwrap_or(0)))
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a.span_start.cmp(&b.span_start))
    });

    deep_nesting.sort_by(|a, b| {
        b.max_nesting
            .unwrap_or(0)
            .cmp(&a.max_nesting.unwrap_or(0))
            .then_with(|| {
                b.branch_count
                    .unwrap_or(0)
                    .cmp(&a.branch_count.unwrap_or(0))
            })
            .then_with(|| a.qualified_name.cmp(&b.qualified_name))
            .then_with(|| a.span_start.cmp(&b.span_start))
    });

    let unmeasured_symbols = if under.is_some() {
        scoped_unmeasured
    } else {
        store_unmeasured_symbols
    };

    BloatSummary {
        oversized_symbols,
        god_files,
        high_arity,
        high_complexity,
        deep_nesting,
        measured_symbols,
        unmeasured_symbols,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(
        path: &str,
        name: &str,
        nodes: Option<u32>,
        lines: Option<u32>,
        arity: Option<u32>,
        branches: Option<u32>,
        nesting: Option<u32>,
    ) -> SymbolMetricsRow {
        SymbolMetricsRow {
            file_path: path.to_string(),
            symbol_name: name.to_string(),
            qualified_name: format!("{path}::{name}"),
            kind: SymbolKind::Function,
            span_start: 0,
            span_end: 100,
            body_nodes: nodes,
            line_span: lines,
            param_arity: arity,
            branch_count: branches,
            max_nesting: nesting,
        }
    }

    #[test]
    fn ranks_all_five_categories_deterministically() {
        let rows = vec![
            row(
                "src/big.rs",
                "huge",
                Some(600),
                Some(120),
                Some(8),
                Some(15),
                Some(5),
            ),
            row(
                "src/big.rs",
                "nested",
                Some(200),
                Some(45),
                Some(2),
                Some(12),
                Some(6),
            ),
            row(
                "src/small.rs",
                "clean",
                Some(50),
                Some(12),
                Some(2),
                Some(1),
                Some(1),
            ),
            row("src/small.rs", "unmeasured", None, None, None, None, None),
        ];
        let thresholds = BloatThresholds {
            min_file_lines: 150,
            ..BloatThresholds::default()
        };
        let summary = analyze_bloat(&rows, 1, &thresholds, None);
        assert_eq!(summary.measured_symbols, 3);
        assert_eq!(summary.unmeasured_symbols, 1);

        assert_eq!(summary.oversized_symbols.len(), 1);
        assert_eq!(summary.oversized_symbols[0].symbol_name, "huge");

        assert_eq!(summary.high_arity.len(), 1);
        assert_eq!(summary.high_arity[0].symbol_name, "huge");

        assert_eq!(summary.high_complexity.len(), 2);
        assert_eq!(summary.high_complexity[0].symbol_name, "huge");
        assert_eq!(summary.high_complexity[1].symbol_name, "nested");

        assert_eq!(summary.deep_nesting.len(), 2);
        assert_eq!(summary.deep_nesting[0].symbol_name, "nested");
        assert_eq!(summary.deep_nesting[1].symbol_name, "huge");

        assert_eq!(summary.god_files.len(), 1);
        assert_eq!(summary.god_files[0].file_path, "src/big.rs");
        assert_eq!(summary.god_files[0].total_line_span, 165);
    }

    #[test]
    fn path_scoping_filters_findings_and_denominators() {
        let rows = vec![
            row(
                "pkg/a.rs",
                "fa",
                Some(500),
                Some(90),
                Some(7),
                Some(11),
                Some(4),
            ),
            row(
                "other/b.rs",
                "fb",
                Some(700),
                Some(150),
                Some(9),
                Some(20),
                Some(6),
            ),
            row("pkg/a.rs", "unm", None, None, None, None, None),
        ];
        let summary = analyze_bloat(&rows, 1, &BloatThresholds::default(), Some("pkg"));
        assert_eq!(summary.measured_symbols, 1);
        assert_eq!(summary.unmeasured_symbols, 1);
        assert_eq!(summary.oversized_symbols.len(), 1);
        assert_eq!(summary.oversized_symbols[0].file_path, "pkg/a.rs");
    }
}
