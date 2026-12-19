//! A closed-world DevMap accuracy gate over small multi-language fixtures.
//!
//! The corpus record (`rust/testdata/accuracy/record.json`) measures DevMap on
//! private repositories, by hand, before a release. This crate is the part of
//! that question that runs everywhere, in seconds, with nothing but the crates
//! it measures: each fixture in [`fixtures::SMOKE_FIXTURES`] is built through the
//! product's own scan, manifest, extract, resolve and analyze path and scored
//! against truth written from the language's semantics.
//!
//! The gates, per fixture, all absolute:
//!
//! * **precision**: every confident (`>= 0.9`) `Calls`/`References` edge to a
//!   fixture function or method is a listed use. The fixtures carry namesakes
//!   (two `compute`s in two modules, two `add`s on two types), so a resolver
//!   that binds by name alone fails here.
//! * **recall**: every listed use is a confident use edge.
//! * **dead**: every symbol nothing reaches is reported dead, in the confident
//!   branch ([`in_confident_branch`]).
//! * **live**: no symbol something reaches is reported dead above the
//!   unconfirmed tier.
//!
//! A gate with nothing to measure fails, and so does a truth row that names a
//! symbol the build does not have: a rate over nothing, or over a misspelt id,
//! would pass without measuring anything.
//!
//! It lives under `src/`, tests included, because embedders vendor DevMap crates
//! by copying `Cargo.toml`, `src/` and `build.rs` only (Waylode's
//! `scripts/vendor-crates.mjs`); `cargo test -p devmap-accuracy-smoke` then runs
//! the same gate against the vendored copies.

pub mod fixtures;

use devmap_analyze::dead_tier::in_confident_branch;
use devmap_analyze::{analyze, AnalysisSummary, HIGHEST_DEGRADED_CONFIDENCE};
use devmap_extract::model::{EdgeKind, Extraction, SymbolKind};
use devmap_extract::{
    collect_project_manifests, extract_all, go_dirs_with_unindexed_files, scan_tree, FileRef,
};
use devmap_resolve::{ResolutionResult, Resolver};
use std::collections::BTreeSet;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub use fixtures::{SmokeFixture, SMOKE_FIXTURES};

/// The confidence an edge needs to count as confident, in thousandths.
const HIGH_MILLIS: i64 = 900;

/// What one fixture built to.
pub struct Built {
    pub extractions: Vec<Extraction>,
    pub resolution: ResolutionResult,
    pub analysis: AnalysisSummary,
}

/// Writes `fixture` to a fresh scratch directory and builds it the way
/// `devmap build` does (scan, manifests, extract, index, resolve, analyze),
/// then removes the directory.
pub fn build_fixture(fixture: &SmokeFixture) -> Result<Built, String> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-accuracy-smoke-{}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        fixture.language
    ));
    let built = write_fixture(&dir, fixture).and_then(|()| build_dir(&dir));
    let cleaned = std::fs::remove_dir_all(&dir)
        .map_err(|e| format!("{}: could not remove scratch: {e}", dir.display()));
    let built = built?;
    cleaned?;
    Ok(built)
}

fn write_fixture(dir: &Path, fixture: &SmokeFixture) -> Result<(), String> {
    if dir.exists() {
        std::fs::remove_dir_all(dir)
            .map_err(|e| format!("{}: stale scratch not removable: {e}", dir.display()))?;
    }
    for (rel, contents) in fixture.files {
        let path: PathBuf = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::write(&path, contents).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    Ok(())
}

fn build_dir(dir: &Path) -> Result<Built, String> {
    let scanned = scan_tree(dir).map_err(|e| format!("{}: scan failed: {e}", dir.display()))?;
    let manifests = collect_project_manifests(dir)
        .map_err(|e| format!("{}: manifests unreadable: {e}", dir.display()))?;
    let refs: Vec<FileRef> = scanned
        .sources
        .iter()
        .map(|(path, source)| FileRef {
            path: path.as_str(),
            source: source.as_str(),
        })
        .collect();
    let extractions = extract_all(&refs);
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    resolver.mark_go_dirs_incomplete(go_dirs_with_unindexed_files(
        dir,
        extractions.iter().map(|ext| ext.file_path.as_str()),
    ));
    let resolution = resolver
        .resolve_all(&extractions)
        .map_err(|e| format!("{}: resolution refused: {e:?}", dir.display()))?;
    let analysis = analyze(&extractions, &resolution);
    Ok(Built {
        extractions,
        resolution,
        analysis,
    })
}

/// `hit` of `total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Ratio {
    pub hit: usize,
    pub total: usize,
}

impl Ratio {
    fn record(&mut self, ok: bool) {
        self.total += 1;
        if ok {
            self.hit += 1;
        }
    }

    /// Met only when measured over at least one row and every row held.
    pub fn met(&self) -> bool {
        self.total > 0 && self.hit == self.total
    }
}

impl fmt::Display for Ratio {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.hit, self.total)
    }
}

/// One fixture's measurement and every way it missed a gate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Score {
    pub language: &'static str,
    pub precision: Ratio,
    pub recall: Ratio,
    pub dead: Ratio,
    pub live: Ratio,
    pub failures: Vec<String>,
}

impl Score {
    pub fn passes(&self) -> bool {
        self.failures.is_empty()
    }
}

impl fmt::Display for Score {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: precision {} recall {} dead {} live {}",
            self.language, self.precision, self.recall, self.dead, self.live
        )?;
        for failure in &self.failures {
            write!(f, "\n  - {failure}")?;
        }
        Ok(())
    }
}

fn is_use(kind: EdgeKind) -> bool {
    !matches!(
        kind,
        EdgeKind::Contains | EdgeKind::MemberOf | EdgeKind::Imports | EdgeKind::Defines
    )
}

/// Scores `built` against `fixture`'s truth. Pure: the tests below feed it
/// deliberately broken builds to show each gate fails.
pub fn score(fixture: &SmokeFixture, built: &Built) -> Score {
    let mut failures = Vec::new();
    let symbols: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| &x.symbols)
        .map(|s| s.qualified_name.as_str())
        .collect();
    let callables: BTreeSet<&str> = built
        .extractions
        .iter()
        .flat_map(|x| &x.symbols)
        .filter(|s| matches!(s.kind, SymbolKind::Function | SymbolKind::Method))
        .map(|s| s.qualified_name.as_str())
        .collect();
    let named = fixture
        .uses
        .iter()
        .flat_map(|(a, b)| [*a, *b])
        .chain(fixture.dead.iter().copied())
        .chain(fixture.live.iter().copied());
    for id in named {
        if !symbols.contains(id) {
            failures.push(format!(
                "truth names {id}, which the build has no symbol for"
            ));
        }
    }

    let truth: BTreeSet<(&str, &str)> = fixture.uses.iter().copied().collect();
    let confident: BTreeSet<(&str, &str)> = built
        .resolution
        .edges
        .iter()
        .filter(|e| is_use(e.edge_kind) && e.confidence.to_millis() >= HIGH_MILLIS)
        .map(|e| (e.source_symbol.as_str(), e.target_symbol.as_str()))
        .collect();

    let mut precision = Ratio::default();
    let judged: BTreeSet<(&str, &str)> = built
        .resolution
        .edges
        .iter()
        .filter(|e| {
            matches!(e.edge_kind, EdgeKind::Calls | EdgeKind::References)
                && e.confidence.to_millis() >= HIGH_MILLIS
                && callables.contains(e.target_symbol.as_str())
                && e.source_symbol != e.target_symbol
        })
        .map(|e| (e.source_symbol.as_str(), e.target_symbol.as_str()))
        .collect();
    for pair in &judged {
        let ok = truth.contains(pair);
        precision.record(ok);
        if !ok {
            failures.push(format!(
                "precision: confident edge {} -> {} is not a use",
                pair.0, pair.1
            ));
        }
    }

    let mut recall = Ratio::default();
    for pair in &truth {
        let ok = confident.contains(pair);
        recall.record(ok);
        if !ok {
            failures.push(format!(
                "recall: use {} -> {} has no confident edge",
                pair.0, pair.1
            ));
        }
    }

    let rows: Vec<(String, &devmap_analyze::DeadSymbolReport)> = built
        .analysis
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| (format!("{}::{}", r.file_path, r.symbol_name), r))
        .collect();
    let mut dead = Ratio::default();
    for id in fixture.dead {
        let ok = rows.iter().any(|(rid, r)| {
            rid == id && in_confident_branch(f64::from(r.confidence), r.exemption_reason.as_deref())
        });
        dead.record(ok);
        if !ok {
            failures.push(format!(
                "dead: {id} is not reported dead in the confident branch"
            ));
        }
    }
    let mut live = Ratio::default();
    for id in fixture.live {
        let wrong = rows.iter().find(|(rid, r)| {
            rid == id
                && (r.confidence > HIGHEST_DEGRADED_CONFIDENCE
                    || in_confident_branch(f64::from(r.confidence), r.exemption_reason.as_deref()))
        });
        live.record(wrong.is_none());
        if let Some((_, r)) = wrong {
            failures.push(format!(
                "live: {id} is reported dead at {:.2} ({})",
                r.confidence,
                r.exemption_reason.as_deref().unwrap_or("no reason")
            ));
        }
    }

    for (name, ratio) in [
        ("precision", precision),
        ("recall", recall),
        ("dead", dead),
        ("live", live),
    ] {
        if ratio.total == 0 {
            failures.push(format!(
                "{name} is unmeasured (nothing to judge), so it cannot pass"
            ));
        }
    }

    Score {
        language: fixture.language,
        precision,
        recall,
        dead,
        live,
        failures,
    }
}

/// Builds and scores every fixture. A fixture that does not build is an
/// error, never a pass.
pub fn run_smoke_suite() -> Vec<Result<Score, String>> {
    SMOKE_FIXTURES
        .iter()
        .map(|f| build_fixture(f).map(|built| score(f, &built)))
        .collect()
}

#[cfg(test)]
mod tests;
