//! Budgeted semantic snapshots (closes X16 — no arbitrary 500-symbol cap).

use devmap_extract::model::{ExtractedSymbol, Extraction, SymbolKind};
use serde::{Deserialize, Serialize};

use crate::model::Response;
use crate::{budget_take, Request};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticSnapshotSymbol {
    pub name: String,
    pub qualified_name: String,
    pub file_path: String,
    pub kind: String,
    pub is_exported: bool,
    pub is_public: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticSnapshot {
    pub file_path: String,
    pub language: String,
    pub symbols: Vec<SemanticSnapshotSymbol>,
    pub shown: u32,
    pub total: u32,
    pub truncated: bool,
}

/// Token cost of one symbol row in a snapshot.
///
/// Shared by the per-file packer and the multi-file one so a symbol costs the
/// same wherever it is counted; two copies of this rate are how a response
/// comes to report a token count it did not spend.
const SNAPSHOT_SYMBOL_TOKENS: u32 = 12;

/// Token cost of a snapshot's own header: its path, language and counts.
const SNAPSHOT_HEADER_TOKENS: u32 = 12;

/// Token cost of one file's snapshot: its header plus the symbol rows it
/// actually carries.
///
/// A flat per-file rate — which this was — charges a snapshot holding 160
/// symbols the same as one holding none, so `tokens_used` stops describing the
/// payload it is supposed to bound.
fn snapshot_tokens(snapshot: &SemanticSnapshot) -> u32 {
    let rows = u32::try_from(snapshot.symbols.len()).unwrap_or(u32::MAX);
    SNAPSHOT_HEADER_TOKENS.saturating_add(rows.saturating_mul(SNAPSHOT_SYMBOL_TOKENS))
}

fn reported_language_of<'a>(
    language: &'a str,
    engine: &'a devmap_extract::model::ExtractionEngine,
) -> &'a str {
    if language == "c" {
        devmap_extract::model::code_language_of(language, engine)
    } else {
        language
    }
}

fn reported_language(ext: &Extraction) -> &str {
    reported_language_of(&ext.language, &ext.engine)
}

fn is_public_symbol_fields(name: &str, is_exported: bool, reported_lang: &str) -> bool {
    match reported_lang {
        "python" => !name.starts_with('_'),
        "rust" => is_exported,
        "go" => is_exported,
        "typescript" | "javascript" | "tsx" => is_exported,
        _ => is_exported || !name.starts_with('_'),
    }
}

pub(crate) fn is_public_symbol(sym: &ExtractedSymbol, ext: &Extraction) -> bool {
    is_public_symbol_fields(&sym.name, sym.is_exported, reported_language(ext))
}

/// Build a budgeted semantic snapshot for one file (X16, X18 per-language public rules).
pub fn semantic_snapshot_for_file(
    ext: &Extraction,
    token_budget: u32,
    public_only: bool,
) -> SemanticSnapshot {
    let mut symbols: Vec<SemanticSnapshotSymbol> = Vec::new();
    for sym in &ext.symbols {
        if sym.kind == SymbolKind::File {
            continue;
        }
        let public = is_public_symbol(sym, ext);
        if public_only && !public {
            continue;
        }
        symbols.push(SemanticSnapshotSymbol {
            name: sym.name.clone(),
            qualified_name: sym.qualified_name.clone(),
            file_path: ext.file_path.clone(),
            kind: format!("{:?}", sym.kind),
            is_exported: sym.is_exported,
            is_public: public,
        });
    }
    symbols.sort_by(|a, b| a.name.cmp(&b.name));
    let resp: Response<SemanticSnapshotSymbol> =
        budget_take(symbols, token_budget, |_| SNAPSHOT_SYMBOL_TOKENS);
    SemanticSnapshot {
        file_path: ext.file_path.clone(),
        language: reported_language(ext).to_string(),
        symbols: resp.items,
        shown: resp.shown,
        total: resp.total,
        truncated: resp.truncated,
    }
}

fn semantic_snapshot_from_stored_file(
    file_path: &str,
    language: &str,
    engine_json: &str,
    stored_symbols: Vec<devmap_store::StoredSnapshotSymbol>,
    token_budget: u32,
    public_only: bool,
) -> anyhow::Result<SemanticSnapshot> {
    let reported_lang: String = if language == "c" {
        let engine: devmap_extract::model::ExtractionEngine = serde_json::from_str(engine_json)
            .map_err(|error| {
                anyhow::anyhow!("stored engine_json for {file_path} is invalid JSON: {error}")
            })?;
        reported_language_of(language, &engine).to_string()
    } else {
        language.to_string()
    };
    let mut symbols: Vec<SemanticSnapshotSymbol> = Vec::new();
    for sym in stored_symbols {
        if sym.kind == "File" {
            continue;
        }
        let public = is_public_symbol_fields(&sym.name, sym.is_exported, &reported_lang);
        if public_only && !public {
            continue;
        }
        symbols.push(SemanticSnapshotSymbol {
            name: sym.name,
            qualified_name: sym.qualified_name,
            file_path: file_path.to_string(),
            kind: sym.kind,
            is_exported: sym.is_exported,
            is_public: public,
        });
    }
    symbols.sort_by(|a, b| a.name.cmp(&b.name));
    let resp: Response<SemanticSnapshotSymbol> =
        budget_take(symbols, token_budget, |_| SNAPSHOT_SYMBOL_TOKENS);
    Ok(SemanticSnapshot {
        file_path: file_path.to_string(),
        language: reported_lang,
        symbols: resp.items,
        shown: resp.shown,
        total: resp.total,
        truncated: resp.truncated,
    })
}

/// Stream budgeted semantic snapshots directly from indexed store tables
/// (`payload_nodes`, `file_payloads`, `file_rows`, `paths`) without
/// decompressing `file_payloads.extraction_json`.
///
/// - When `req.query` is non-empty, filters `paths.path = ?2` inside SQLite so
///   only matching rows are read.
/// - When `req.query` is empty, streams files ordered by `paths.path ASC`,
///   stops immediately once `req.token_budget` is exhausted, and computes
///   `total` from an indexed `file_rows` count query.
pub fn semantic_snapshots_from_store(
    store: &devmap_store::Store,
    req: Request<String>,
) -> anyhow::Result<Response<SemanticSnapshot>> {
    let path = req.query.trim();
    let path_filter = (!path.is_empty()).then_some(path);
    let mut items: Vec<SemanticSnapshot> = Vec::new();
    let mut tokens_used = 0u32;
    let mut matched_files = 0u32;
    let mut build_error: Option<anyhow::Error> = None;

    store.for_each_latest_snapshot_file(
        path_filter,
        |file_path, language, engine_json, symbols| {
            matched_files = matched_files.saturating_add(1);
            match semantic_snapshot_from_stored_file(
                file_path,
                language,
                engine_json,
                symbols,
                req.token_budget,
                true,
            ) {
                Ok(snapshot) => {
                    let cost = snapshot_tokens(&snapshot);
                    if cost > req.token_budget.saturating_sub(tokens_used) {
                        return false;
                    }
                    tokens_used += cost;
                    items.push(snapshot);
                    true
                }
                Err(err) => {
                    build_error = Some(err);
                    false
                }
            }
        },
    )?;
    if let Some(err) = build_error {
        return Err(err);
    }

    let total = if path_filter.is_some() {
        matched_files
    } else {
        store.latest_file_count()?
    };
    let shown = items.len() as u32;
    let hidden = total.saturating_sub(shown);
    Ok(Response {
        index_state: crate::model::IndexState::Ready,
        recovery_action: None,
        source_freshness: crate::model::SourceFreshness::unverified(
            "whole-tree source freshness was not checked for this answer",
        ),
        total,
        shown,
        hidden,
        truncated: hidden > 0,
        tokens_used,
        items,
        resolution: crate::model::ResolutionAvailability::Available,
        walk_incomplete: None,
        honesty: crate::honesty::HonestySummary::default(),
        rungs: None,
        dead_clusters: None,
        dead_clusters_truncated: 0,
        dead_clusters_incomplete: None,
        unreachable_files: None,
        unwired_candidates: None,
        unwired_excluded: None,
        unwired_incomplete: None,
        access_accounting: None,
        excluded: None,
        unresolved_namesakes: None,
        note: None,
        scope: None,
        recovery: None,
    })
}

pub fn semantic_snapshots(
    extractions: &[Extraction],
    req: Request<String>,
) -> Response<SemanticSnapshot> {
    let path = req.query.trim();
    let mut out = Vec::new();
    for ext in extractions {
        if !path.is_empty() && ext.file_path != path {
            continue;
        }
        out.push(semantic_snapshot_for_file(ext, req.token_budget, true));
    }
    out.sort_by(|a, b| a.file_path.cmp(&b.file_path));
    let total = out.len() as u32;
    // The requested budget, not a multiple of it. This took
    // `token_budget * 10` and then reported the tokens it spent verbatim, so a
    // 2,000-token request could answer `tokens_used: 20000` — and
    // `DevMapClient._budgeted` raises on any response over its budget, which
    // turned a large answer into a client-side error rather than a truncated
    // one.
    let resp = budget_take(out, req.token_budget, snapshot_tokens);
    let hidden = total.saturating_sub(resp.shown);
    Response {
        index_state: resp.index_state,
        recovery_action: resp.recovery_action,
        source_freshness: crate::model::SourceFreshness::unverified(
            "whole-tree source freshness was not checked for this answer",
        ),
        total,
        shown: resp.shown,
        hidden,
        // `truncated` means exactly "something was withheld". Deriving it from
        // `hidden` keeps the flag and the count from ever disagreeing.
        truncated: hidden > 0,
        tokens_used: resp.tokens_used,
        items: resp.items,
        resolution: resp.resolution,
        walk_incomplete: None,
        honesty: crate::honesty::HonestySummary::default(),
        rungs: None,
        // A snapshot re-frames one answer's counters; it does not produce a
        // dead-code answer, so it carries neither cluster field.
        dead_clusters: None,
        dead_clusters_truncated: 0,
        dead_clusters_incomplete: None,
        unreachable_files: None,
        unwired_candidates: None,
        unwired_excluded: None,
        unwired_incomplete: None,
        excluded: None,
        unresolved_namesakes: None,
        note: None,
        scope: None,
        recovery: None,
        access_accounting: None,
    }
}

#[cfg(all(test, feature = "parse"))]
mod tests {
    use super::*;
    use devmap_extract::extract_file;

    fn symbol(name: &str, is_exported: bool) -> ExtractedSymbol {
        ExtractedSymbol {
            name: name.to_string(),
            qualified_name: format!("f::{name}"),
            kind: SymbolKind::Function,
            span: devmap_extract::model::Span {
                start_byte: 0,
                end_byte: 1,
            },
            is_exported,
            docstring: None,
            signature: None,
            parent_symbol: None,
            body_signature: None,
            declaration_hash: None,
            return_type: None,
            php_namespace: None,
        }
    }

    fn extraction_in(language: &str) -> Extraction {
        let mut ext = extract_file("f.py", "def x(): pass\n");
        ext.language = language.to_string();
        ext
    }

    /// Each language's public-symbol rule asserted where it *differs* from the
    /// fallback.
    ///
    /// Mutation testing deleted every arm of this match without a single
    /// failure, because the surrounding tests only used inputs where the arm
    /// and the `_` fallback happen to agree. An arm that can be deleted
    /// unnoticed is an arm no test actually pins: each case below is chosen so
    /// the arm and the fallback disagree.
    #[test]
    fn per_language_public_rules_differ_from_the_fallback() {
        // Python is name-based, not export-based: a dunder/underscore name is
        // private even when the extractor marked it exported. The fallback
        // (`is_exported || !starts_with('_')`) would call this public.
        assert!(!is_public_symbol(
            &symbol("_private", true),
            &extraction_in("python")
        ));
        assert!(is_public_symbol(
            &symbol("visible", false),
            &extraction_in("python")
        ));

        // Rust, Go and TS/JS are export-based only: an unexported name without
        // a leading underscore is private, where the fallback would call it
        // public.
        for language in ["rust", "go", "typescript", "javascript", "tsx"] {
            assert!(
                !is_public_symbol(&symbol("helper", false), &extraction_in(language)),
                "{language}: an unexported symbol must not be public merely for \
                 lacking a leading underscore"
            );
            assert!(
                is_public_symbol(&symbol("Helper", true), &extraction_in(language)),
                "{language}: an exported symbol must be public"
            );
        }

        // The fallback itself is a disjunction, and both halves matter.
        assert!(is_public_symbol(
            &symbol("_odd", true),
            &extraction_in("ruby")
        ));
        assert!(is_public_symbol(
            &symbol("plain", false),
            &extraction_in("ruby")
        ));
        assert!(!is_public_symbol(
            &symbol("_hidden", false),
            &extraction_in("ruby")
        ));
    }

    /// Path filtering and truncation accounting in `semantic_snapshots`.
    ///
    /// Mutation testing flipped every operator in this function's filter and
    /// its truncation arithmetic without a failure: `&&` to `||`, the `!` on
    /// the empty-path check deleted, `!=` to `==`, and `<` to `>`/`==`/`<=`.
    /// The filter decides *which* file a caller gets back and the arithmetic
    /// decides whether a partial answer is labelled partial — both are
    /// wrong-answer surfaces, not cosmetic ones.
    #[test]
    fn snapshot_filtering_and_truncation_accounting() {
        let a = extract_file("a.py", "def alpha(): pass\n");
        let b = extract_file("b.py", "def beta(): pass\n");
        let all = vec![a, b];

        // An empty query means "every file"; a non-empty one means exactly that
        // file. Flipping either half of the guard breaks one of these.
        let every = semantic_snapshots(
            &all,
            Request {
                query: String::new(),
                token_budget: 10_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
        );
        assert_eq!(every.total, 2, "an empty query must return every file");
        assert!(
            !every.truncated,
            "a complete answer must not claim truncation"
        );

        let one = semantic_snapshots(
            &all,
            Request {
                query: "b.py".to_string(),
                token_budget: 10_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
        );
        assert_eq!(one.total, 1, "a path query must select exactly that file");
        assert_eq!(one.items.len(), 1);
        assert_eq!(
            one.items[0].file_path, "b.py",
            "and it must be the right one"
        );

        // A budget too small to hold every file must report the shortfall
        // honestly: shown below total, hidden making up the difference, and
        // `truncated` set. A capped sample presented as complete is the failure
        // this pins.
        let squeezed = semantic_snapshots(
            &all,
            Request {
                query: String::new(),
                token_budget: 1,
                min_confidence: 0.0,
                max_depth: 1,
            },
        );
        assert_eq!(squeezed.total, 2);
        assert!(
            squeezed.shown < squeezed.total,
            "a 1-token budget cannot show both files"
        );
        assert!(
            squeezed.truncated,
            "an answer that dropped items must be labelled truncated"
        );
        assert_eq!(
            squeezed.hidden,
            squeezed.total - squeezed.shown,
            "hidden must account for exactly the items not shown"
        );
    }

    #[test]
    fn test_x16_budgeted_truncation_not_hard_cap() {
        // closes X16
        let mut src = String::new();
        for i in 0..600 {
            src.push_str(&format!("def sym_{i}(): pass\n"));
        }
        let ext = extract_file("big.py", &src);
        let snap = semantic_snapshot_for_file(&ext, 200, true);
        assert_eq!(snap.total, 600);
        assert!(snap.truncated);
        assert!(snap.shown < snap.total);
        assert!(snap.shown > 0);
    }

    #[test]
    fn test_x18_python_private_filtered_when_public_only() {
        // closes X18
        let ext = extract_file("mod.py", "def public_fn(): pass\ndef _private(): pass\n");
        let snap = semantic_snapshot_for_file(&ext, 2000, true);
        assert!(snap.symbols.iter().any(|s| s.name == "public_fn"));
        assert!(!snap.symbols.iter().any(|s| s.name == "_private"));
    }

    #[test]
    fn store_snapshots_match_extraction_snapshots_across_languages_and_budgets() {
        let extractions = vec![
            extract_file(
                "src/app.py",
                "def run():\n    return _helper()\n\ndef _helper():\n    return 1\n",
            ),
            extract_file(
                "src/lib.rs",
                "pub fn serve() -> u32 { helper() }\nfn helper() -> u32 { 42 }\n",
            ),
            extract_file(
                "web/index.ts",
                "export function mount(): void { init(); }\nfunction init(): void {}\n",
            ),
            extract_file(
                "pkg/server.go",
                "package pkg\nfunc Start() {}\nfunc internal() {}\n",
            ),
        ];
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = devmap_analyze::analyze(&extractions, &resolution);
        let store = devmap_store::Store::open_in_memory().unwrap();
        store
            .save_generation(&extractions, &resolution, &analysis)
            .unwrap();

        let requests = [
            // All files, generous budget
            Request {
                query: String::new(),
                token_budget: 20_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            // All files, tight budget (triggers early-stop + truncation accounting)
            Request {
                query: String::new(),
                token_budget: 20,
                min_confidence: 0.0,
                max_depth: 1,
            },
            // Single existing file
            Request {
                query: "src/lib.rs".to_string(),
                token_budget: 10_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
            // Missing file
            Request {
                query: "does/not/exist.py".to_string(),
                token_budget: 10_000,
                min_confidence: 0.0,
                max_depth: 1,
            },
        ];

        for req in requests {
            let expected = semantic_snapshots(&extractions, req.clone());
            let actual = semantic_snapshots_from_store(&store, req.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(&actual).unwrap(),
                serde_json::to_value(&expected).unwrap(),
                "store snapshots diverged for query={:?}, budget={}",
                req.query,
                req.token_budget
            );
        }
    }
}
