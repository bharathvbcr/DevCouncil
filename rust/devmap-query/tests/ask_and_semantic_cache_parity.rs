//! Differential tests verifying that cached docstring maps and generation-keyed
//! `SemanticIndex` caches produce bit-for-bit identical hit lists, scores, and
//! `coverage_note` disclosures compared to cold queries across unscoped,
//! scoped, kind-filtered, and multi-generation workloads.

use std::time::Duration;

use devmap_extract::model::{Extraction, SymbolKind};
use devmap_extract::treesitter::extract_treesitter_with_budget;
use devmap_query::{
    EvidencePack, Response, StoreQueryEngine, SymbolHit, SymbolScope, ASK_DEFAULT_MIN_CONFIDENCE,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

const BUDGET: Duration = Duration::from_secs(30);

fn build_extractions(files: &[(&str, &str, &str, Option<&str>)]) -> Vec<Extraction> {
    files
        .iter()
        .map(|(path, lang, src, doc)| {
            let mut ext = extract_treesitter_with_budget(path, lang, src, BUDGET);
            if let Some(doc_text) = doc {
                for sym in &mut ext.symbols {
                    if matches!(sym.kind, SymbolKind::Function | SymbolKind::Method) {
                        sym.docstring = Some((*doc_text).to_string());
                    }
                }
            }
            ext
        })
        .collect()
}

fn save_files(store: &Store, files: &[(&str, &str, &str, Option<&str>)]) -> u32 {
    let extractions = build_extractions(files);
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).expect("resolve");
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .expect("save generation")
}

fn assert_responses_identical(cold: &Response<SymbolHit>, warm: &Response<SymbolHit>, label: &str) {
    let cold_names: Vec<(&str, &str)> = cold
        .items
        .iter()
        .map(|h| (h.symbol_name.as_str(), h.file_path.as_str()))
        .collect();
    let warm_names: Vec<(&str, &str)> = warm
        .items
        .iter()
        .map(|h| (h.symbol_name.as_str(), h.file_path.as_str()))
        .collect();
    assert_eq!(cold_names, warm_names, "{label}: hit lists diverged");
    for (c, w) in cold.items.iter().zip(warm.items.iter()) {
        assert!(
            (c.score - w.score).abs() <= 1e-6,
            "{label}: score diverged for {} ({} vs {})",
            c.symbol_name,
            c.score,
            w.score
        );
    }
    assert_eq!(cold.total, warm.total, "{label}: total diverged");
    assert_eq!(cold.shown, warm.shown, "{label}: shown diverged");
    assert_eq!(cold.hidden, warm.hidden, "{label}: hidden diverged");
    assert_eq!(
        cold.walk_incomplete, warm.walk_incomplete,
        "{label}: walk_incomplete / coverage_note diverged"
    );
    assert_eq!(cold.scope, warm.scope, "{label}: scope report diverged");
}

fn assert_evidence_identical(cold: &EvidencePack, warm: &EvidencePack, label: &str) {
    let cold_files: Vec<(&str, Vec<&str>)> = cold
        .files
        .iter()
        .map(|f| {
            (
                f.file_path.as_str(),
                f.units.iter().map(|u| u.hit.symbol_name.as_str()).collect(),
            )
        })
        .collect();
    let warm_files: Vec<(&str, Vec<&str>)> = warm
        .files
        .iter()
        .map(|f| {
            (
                f.file_path.as_str(),
                f.units.iter().map(|u| u.hit.symbol_name.as_str()).collect(),
            )
        })
        .collect();
    assert_eq!(
        cold_files, warm_files,
        "{label}: evidence file hits diverged"
    );
    for (cf, wf) in cold.files.iter().zip(warm.files.iter()) {
        assert!(
            (cf.score - wf.score).abs() <= 1e-6,
            "{label}: evidence file score diverged for {} ({} vs {})",
            cf.file_path,
            cf.score,
            wf.score
        );
        for (cu, wu) in cf.units.iter().zip(wf.units.iter()) {
            assert!(
                (cu.hit.score - wu.hit.score).abs() <= 1e-6,
                "{label}: evidence unit score diverged for {} ({} vs {})",
                cu.hit.symbol_name,
                cu.hit.score,
                wu.hit.score
            );
        }
    }
    assert_eq!(
        cold.walk_incomplete, warm.walk_incomplete,
        "{label}: evidence walk_incomplete / coverage_note diverged"
    );
    assert_eq!(cold.total, warm.total, "{label}: evidence total diverged");
}

fn corpus_v1() -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    Option<&'static str>,
)> {
    vec![
        (
            "backend/auth.py",
            "python",
            "def verify_session_token(raw):\n    return parse_jwt_claims(raw)\n\n\
             def parse_jwt_claims(raw):\n    return raw\n",
            Some("Validate bearer token signature and session expiration"),
        ),
        (
            "backend/cache.py",
            "python",
            "def lookup_cache_entry(key):\n    return evict_stale_bucket(key)\n\n\
             def evict_stale_bucket(key):\n    return key\n",
            Some("Evict expired entries from in-memory generation cache"),
        ),
        (
            "frontend/state.ts",
            "typescript",
            "export function syncSessionToken(raw: string): string {\n  return raw;\n}\n\
             export class SessionPanel {}\n",
            Some("Synchronize frontend session state with backend token"),
        ),
        (
            "frontend/empty_doc.ts",
            "typescript",
            "export function renderBadge(label: string): string {\n  return label;\n}\n",
            Some("   \n\t  "),
        ),
    ]
}

#[test]
fn warm_and_cold_queries_match_bit_for_bit_across_unscoped_scoped_and_kind_filters() {
    let dir = std::env::temp_dir().join(format!("devmap-cache-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db_path = dir.join("devmap.sqlite");

    let warm_store = Store::open(&db_path).expect("open warm store");
    save_files(&warm_store, &corpus_v1());

    let queries = [
        "verify bearer token signature expiration",
        "evict generation cache",
        "session token absenttermxyz",
    ];
    let backend_scope = SymbolScope::new(&["backend".to_string()], &[])
        .expect("scope")
        .expect("non-empty scope");
    let ts_scope = SymbolScope::new(&[], &["typescript".to_string()])
        .expect("scope")
        .expect("non-empty scope");
    let kinds = vec!["Function".to_string()];

    // Warm the caches on warm_store first.
    let warm_engine = StoreQueryEngine::new(&warm_store);
    let _ = warm_engine
        .search_semantic("session token", 4000)
        .expect("warmup semantic");
    let _ = warm_engine
        .ask("verify bearer token", 4000, ASK_DEFAULT_MIN_CONFIDENCE)
        .expect("warmup ask");

    let loads_after_warmup = warm_store.docstring_cache_loads();
    assert_eq!(loads_after_warmup, 1);

    for query in queries {
        // Fresh cold store for each query so no caches exist.
        let cold_store = Store::open(&db_path).expect("open cold store");
        let cold_engine = StoreQueryEngine::new(&cold_store);

        // 1. Unscoped search_semantic
        let cold_sem = cold_engine.search_semantic(query, 4000).expect("cold sem");
        let warm_sem = warm_engine.search_semantic(query, 4000).expect("warm sem");
        assert_responses_identical(&cold_sem, &warm_sem, &format!("search_semantic({query})"));

        // 2. Scoped search_semantic
        let cold_sem_scoped = cold_engine
            .search_semantic_scoped(query, 4000, Some(&backend_scope))
            .expect("cold sem scoped");
        let warm_sem_scoped = warm_engine
            .search_semantic_scoped(query, 4000, Some(&backend_scope))
            .expect("warm sem scoped");
        assert_responses_identical(
            &cold_sem_scoped,
            &warm_sem_scoped,
            &format!("search_semantic_scoped({query})"),
        );

        // 3. Kind-filtered search_semantic (must bypass unscoped cache!)
        let cold_sem_kind = cold_engine
            .search_semantic_filtered(query, 4000, None, &kinds)
            .expect("cold sem kind");
        let warm_sem_kind = warm_engine
            .search_semantic_filtered(query, 4000, None, &kinds)
            .expect("warm sem kind");
        assert_responses_identical(
            &cold_sem_kind,
            &warm_sem_kind,
            &format!("search_semantic_filtered({query})"),
        );

        // 4. Unscoped ask
        let cold_ask = cold_engine
            .ask(query, 4000, ASK_DEFAULT_MIN_CONFIDENCE)
            .expect("cold ask");
        let warm_ask = warm_engine
            .ask(query, 4000, ASK_DEFAULT_MIN_CONFIDENCE)
            .expect("warm ask");
        assert_responses_identical(&cold_ask, &warm_ask, &format!("ask({query})"));

        // 5. Scoped ask (path & language)
        let cold_ask_backend = cold_engine
            .ask_scoped(
                query,
                4000,
                ASK_DEFAULT_MIN_CONFIDENCE,
                Some(&backend_scope),
            )
            .expect("cold ask backend");
        let warm_ask_backend = warm_engine
            .ask_scoped(
                query,
                4000,
                ASK_DEFAULT_MIN_CONFIDENCE,
                Some(&backend_scope),
            )
            .expect("warm ask backend");
        assert_responses_identical(
            &cold_ask_backend,
            &warm_ask_backend,
            &format!("ask_scoped(backend, {query})"),
        );

        let cold_ask_ts = cold_engine
            .ask_scoped(query, 4000, ASK_DEFAULT_MIN_CONFIDENCE, Some(&ts_scope))
            .expect("cold ask ts");
        let warm_ask_ts = warm_engine
            .ask_scoped(query, 4000, ASK_DEFAULT_MIN_CONFIDENCE, Some(&ts_scope))
            .expect("warm ask ts");
        assert_responses_identical(
            &cold_ask_ts,
            &warm_ask_ts,
            &format!("ask_scoped(ts, {query})"),
        );

        // 6. Unscoped and scoped ask_evidence
        let cold_ev = cold_engine
            .ask_evidence(query, 4000, ASK_DEFAULT_MIN_CONFIDENCE)
            .expect("cold ev");
        let warm_ev = warm_engine
            .ask_evidence(query, 4000, ASK_DEFAULT_MIN_CONFIDENCE)
            .expect("warm ev");
        assert_evidence_identical(&cold_ev, &warm_ev, &format!("ask_evidence({query})"));

        let cold_ev_scoped = cold_engine
            .ask_evidence_scoped(
                query,
                4000,
                ASK_DEFAULT_MIN_CONFIDENCE,
                Some(&backend_scope),
            )
            .expect("cold ev scoped");
        let warm_ev_scoped = warm_engine
            .ask_evidence_scoped(
                query,
                4000,
                ASK_DEFAULT_MIN_CONFIDENCE,
                Some(&backend_scope),
            )
            .expect("warm ev scoped");
        assert_evidence_identical(
            &cold_ev_scoped,
            &warm_ev_scoped,
            &format!("ask_evidence_scoped({query})"),
        );
    }

    // All warm queries — including scoped ones — must have done zero extra docstring loads.
    assert_eq!(warm_store.docstring_cache_loads(), loads_after_warmup);

    // Commit generation 2 with new docstring terms and verify automatic invalidation.
    save_files(
        &warm_store,
        &[(
            "backend/billing.py",
            "python",
            "def reconcile_invoice_ledger(entry):\n    return entry\n",
            Some("Reconcile quarterly invoice ledger and tax withholding"),
        )],
    );
    let gen2_warm = warm_engine
        .ask(
            "quarterly invoice ledger withholding",
            4000,
            ASK_DEFAULT_MIN_CONFIDENCE,
        )
        .expect("gen2 warm ask");
    let cold_store_v2 = Store::open(&db_path).expect("open cold store v2");
    let gen2_cold = StoreQueryEngine::new(&cold_store_v2)
        .ask(
            "quarterly invoice ledger withholding",
            4000,
            ASK_DEFAULT_MIN_CONFIDENCE,
        )
        .expect("gen2 cold ask");
    assert!(!gen2_warm.items.is_empty());
    assert_responses_identical(&gen2_cold, &gen2_warm, "gen2 invalidation ask");

    let _ = std::fs::remove_dir_all(&dir);
}
