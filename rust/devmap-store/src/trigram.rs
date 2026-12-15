//! Bounded trigram extraction and fuzzy candidate ranking for `devmap-store`.
//!
//! Shared between the store's persisted trigram index (`trigram_terms`,
//! `trigram_postings`, `payload_trigram_terms`), stacked-lane delta merging,
//! and route/relationship recovery ranking in `devmap-query`.

use std::collections::{BTreeSet, HashSet};

use devmap_extract::secret::WITHHELD_LITERAL_VALUE;

/// Category of an indexed trigram term.
///
/// The integer discriminant is persisted in `trigram_terms.kind` and
/// `trigram_postings.kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(i64)]
pub enum TrigramKind {
    Symbol = 1,
    Path = 2,
    Literal = 3,
}

impl TrigramKind {
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Symbol => "symbol",
            Self::Path => "path",
            Self::Literal => "literal",
        }
    }
}

/// A ranked fuzzy suggestion returned by the store's trigram lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyCandidate {
    pub value: String,
    /// Similarity score in `0..=100` (higher is closer).
    pub score: u32,
}

/// Minimum character length required to form a trigram.
pub const MIN_TRIGRAM_CHARS: usize = 3;
/// Maximum character length of an indexed symbol or path term.
pub const MAX_SYMBOL_OR_PATH_CHARS: usize = 160;
/// Maximum character length of an indexed literal term.
pub const MAX_LITERAL_CHARS: usize = 96;
/// Maximum distinct trigrams persisted per indexed term.
pub const MAX_TRIGRAMS_PER_TERM: usize = 64;
/// Maximum distinct trigrams queried from a user query string.
pub const MAX_QUERY_TRIGRAMS: usize = 24;
/// Maximum distinct literal values indexed per file payload.
pub const MAX_LITERALS_PER_PAYLOAD: usize = 256;
/// Maximum candidate `term_id`s fetched from SQLite before in-memory reranking.
pub const MAX_CANDIDATE_POOL: usize = 200;
/// Default minimum similarity score (`0..=100`) to keep a candidate.
pub const DEFAULT_MIN_SCORE: u32 = 25;

/// Normalize a term or query for trigram extraction and comparison.
pub fn normalize_term(raw: &str) -> String {
    raw.trim().to_lowercase()
}

/// Whether `raw` is eligible to be persisted in the trigram index for `kind`.
pub fn is_indexable(kind: TrigramKind, raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.as_bytes().contains(&0) {
        return false;
    }
    if trimmed.chars().any(char::is_control) {
        return false;
    }
    let char_len = trimmed.chars().count();
    if char_len < MIN_TRIGRAM_CHARS {
        return false;
    }
    match kind {
        TrigramKind::Symbol | TrigramKind::Path => char_len <= MAX_SYMBOL_OR_PATH_CHARS,
        TrigramKind::Literal => trimmed != WITHHELD_LITERAL_VALUE && char_len <= MAX_LITERAL_CHARS,
    }
}

/// Extract up to `max_trigrams` unique normalized 3-character trigrams from `text`.
pub fn extract_trigrams(text: &str, max_trigrams: usize) -> Vec<String> {
    if max_trigrams == 0 {
        return Vec::new();
    }
    let norm = normalize_term(text);
    let chars: Vec<char> = norm.chars().collect();
    if chars.len() < MIN_TRIGRAM_CHARS {
        return Vec::new();
    }
    let mut set = BTreeSet::new();
    for window in chars.windows(3) {
        let mut tri = String::with_capacity(6);
        tri.push(window[0]);
        tri.push(window[1]);
        tri.push(window[2]);
        set.insert(tri);
        if set.len() >= max_trigrams {
            break;
        }
    }
    set.into_iter().collect()
}

/// Bounded Levenshtein edit distance on two character slices.
fn levenshtein(a: &[char], b: &[char]) -> usize {
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    // Ensure `b` is the shorter slice for O(min(m, n)) memory.
    if a.len() < b.len() {
        return levenshtein(b, a);
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn segment_tail(s: &str) -> &str {
    s.rsplit(['/', ':', '.'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(s)
}

fn pair_similarity(q: &str, c: &str) -> u32 {
    if q.is_empty() || c.is_empty() {
        return 0;
    }
    if q == c {
        return 100;
    }
    let q_chars: Vec<char> = q.chars().collect();
    let c_chars: Vec<char> = c.chars().collect();
    let max_len = q_chars.len().max(c_chars.len());
    if max_len == 0 {
        return 0;
    }

    // Trigram Dice overlap.
    let q_tris = extract_trigrams(q, MAX_TRIGRAMS_PER_TERM);
    let c_tris = extract_trigrams(c, MAX_TRIGRAMS_PER_TERM);
    let dice = if !q_tris.is_empty() && !c_tris.is_empty() {
        let q_set: HashSet<&str> = q_tris.iter().map(String::as_str).collect();
        let overlap = c_tris
            .iter()
            .filter(|tri| q_set.contains(tri.as_str()))
            .count();
        (2.0 * overlap as f64) / (q_tris.len() + c_tris.len()) as f64
    } else {
        0.0
    };

    // Normalized Levenshtein similarity (bounded to avoid O(N^2) on huge strings).
    let edit_sim = if q_chars.len() <= 160 && c_chars.len() <= 160 {
        let dist = levenshtein(&q_chars, &c_chars);
        1.0 - (dist as f64 / max_len as f64)
    } else {
        0.0
    };

    let mut score = (dice * 0.55 + edit_sim * 0.45) * 100.0;
    if c.starts_with(q) || q.starts_with(c) {
        score = score.max(72.0) + 12.0;
    } else if c.contains(q) || q.contains(c) {
        score = score.max(60.0) + 8.0;
    }

    (score.round() as u32).min(99)
}

/// Compute a `0..=100` similarity score between `query` and `candidate`.
pub fn similarity_score(query: &str, candidate: &str) -> u32 {
    let q = normalize_term(query);
    let c = normalize_term(candidate);
    let full = pair_similarity(&q, &c);
    // Also compare tail segments (basename for paths, leaf name for qualified symbols)
    // so a typo in a filename or method name still scores highly against a full path.
    let q_tail = segment_tail(&q);
    let c_tail = segment_tail(&c);
    let tail = if q_tail != q || c_tail != c {
        // Slight discount so exact full-path matches outrank tail-only matches.
        pair_similarity(q_tail, c_tail).saturating_sub(4)
    } else {
        0
    };
    full.max(tail)
}

/// Deduplicate, score, filter, and rank `candidates` against `query`.
pub fn rank_candidates<I, S>(
    query: &str,
    candidates: I,
    limit: usize,
    min_score: u32,
) -> Vec<FuzzyCandidate>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    if limit == 0 || query.trim().is_empty() {
        return Vec::new();
    }
    let query_len = query.trim().chars().count();
    let mut seen = HashSet::new();
    let mut scored: Vec<(u32, usize, String)> = Vec::new();
    for cand in candidates {
        let value = cand.into();
        if !seen.insert(value.clone()) {
            continue;
        }
        let score = similarity_score(query, &value);
        if score >= min_score {
            let len_diff = value.chars().count().abs_diff(query_len);
            scored.push((score, len_diff, value));
        }
    }
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });
    scored
        .into_iter()
        .take(limit)
        .map(|(score, _, value)| FuzzyCandidate { value, score })
        .collect()
}

/// Persist one candidate term (if indexable), its bounded trigrams, and its
/// link to `payload_id`. Idempotent via `INSERT OR IGNORE`.
pub(crate) fn index_payload_term(
    conn: &rusqlite::Connection,
    payload_id: i64,
    kind: TrigramKind,
    raw: &str,
) -> rusqlite::Result<()> {
    if !is_indexable(kind, raw) {
        return Ok(());
    }
    let value = raw.trim();
    let norm = normalize_term(value);
    let trigrams = extract_trigrams(&norm, MAX_TRIGRAMS_PER_TERM);
    if trigrams.is_empty() {
        return Ok(());
    }
    let kind_id = kind.as_i64();
    conn.prepare_cached(
        "INSERT OR IGNORE INTO trigram_terms (kind, value, value_norm) VALUES (?1, ?2, ?3)",
    )?
    .execute(rusqlite::params![kind_id, value, norm])?;
    let term_id: i64 = conn
        .prepare_cached("SELECT term_id FROM trigram_terms WHERE kind = ?1 AND value = ?2")?
        .query_row(rusqlite::params![kind_id, value], |row| row.get(0))?;
    let inserted_link = conn
        .prepare_cached(
            "INSERT OR IGNORE INTO payload_trigram_terms (payload_id, term_id) VALUES (?1, ?2)",
        )?
        .execute(rusqlite::params![payload_id, term_id])?;
    if inserted_link > 0 {
        let mut post_stmt = conn.prepare_cached(
            "INSERT OR IGNORE INTO trigram_postings (kind, trigram, term_id) VALUES (?1, ?2, ?3)",
        )?;
        for tri in trigrams {
            post_stmt.execute(rusqlite::params![kind_id, tri, term_id])?;
        }
    }
    Ok(())
}

/// Remove `trigram_terms` and their `trigram_postings` that no longer have any
/// referencing row in `payload_trigram_terms`.
pub(crate) fn prune_orphan_trigram_terms(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "DELETE FROM trigram_postings
          WHERE term_id NOT IN (SELECT DISTINCT term_id FROM payload_trigram_terms);
         DELETE FROM trigram_terms
          WHERE term_id NOT IN (SELECT DISTINCT term_id FROM payload_trigram_terms);",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_trigrams_is_case_insensitive_and_bounded() {
        let tris = extract_trigrams("LoadConfig", MAX_TRIGRAMS_PER_TERM);
        assert!(tris.contains(&"loa".to_string()));
        assert!(tris.contains(&"oad".to_string()));
        assert!(tris.contains(&"fig".to_string()));
        assert_eq!(tris.len(), 8);

        let long = "a".repeat(20) + &"bcdefghijklmnopqrstuvwxyz".repeat(5);
        let capped = extract_trigrams(&long, 10);
        assert_eq!(capped.len(), 10);
    }

    #[test]
    fn is_indexable_enforces_length_and_withheld_guards() {
        assert!(!is_indexable(TrigramKind::Symbol, "ab"));
        assert!(is_indexable(TrigramKind::Symbol, "abc"));
        assert!(!is_indexable(TrigramKind::Literal, WITHHELD_LITERAL_VALUE));
        assert!(!is_indexable(TrigramKind::Literal, "line1\nline2"));
        assert!(!is_indexable(
            TrigramKind::Literal,
            &"x".repeat(MAX_LITERAL_CHARS + 1)
        ));
        assert!(is_indexable(
            TrigramKind::Literal,
            &"x".repeat(MAX_LITERAL_CHARS)
        ));
    }

    #[test]
    fn rank_candidates_prefers_closer_typos() {
        let ranked = rank_candidates(
            "LoadConfg",
            [
                "unrelated_fn",
                "LoadConfig",
                "LoadConnection",
                "ConfigLoader",
            ],
            3,
            DEFAULT_MIN_SCORE,
        );
        assert!(!ranked.is_empty());
        assert_eq!(ranked[0].value, "LoadConfig");
        assert!(ranked[0].score > 70);
    }

    #[cfg(feature = "parse")]
    fn make_extraction(
        path: &str,
        symbols: &[(&str, &str)],
        literals: &[(&str, u32)],
    ) -> devmap_extract::Extraction {
        let mut ext = devmap_extract::extract_file(path, "");
        ext.language = "rust".to_string();
        ext.content_hash = (symbols.len() as u64)
            .wrapping_mul(31)
            .wrapping_add(literals.len() as u64)
            .wrapping_add(path.len() as u64);
        for (i, (name, qname)) in symbols.iter().enumerate() {
            ext.symbols.push(devmap_extract::ExtractedSymbol {
                name: (*name).to_string(),
                qualified_name: (*qname).to_string(),
                kind: devmap_extract::SymbolKind::Function,
                span: devmap_extract::Span {
                    start_byte: i * 10,
                    end_byte: i * 10 + 9,
                },
                is_exported: true,
                docstring: None,
                signature: Some(format!("pub fn {name}()")),
                parent_symbol: None,
                body_signature: None,
                declaration_hash: None,
                return_type: None,
                php_namespace: None,
            });
        }
        for (i, (val, line)) in literals.iter().enumerate() {
            ext.literals.push(devmap_extract::ExtractedLiteral {
                value: (*val).to_string(),
                start_byte: i * 16,
                line: *line,
                enclosing_qualified_name: symbols
                    .first()
                    .map(|(_, q)| (*q).to_string())
                    .unwrap_or_default(),
                enclosing_name: symbols
                    .first()
                    .map(|(n, _)| (*n).to_string())
                    .unwrap_or_default(),
            });
        }
        ext
    }

    #[cfg(feature = "parse")]
    fn resolve_empty(exts: &[devmap_extract::Extraction]) -> devmap_resolve::ResolutionResult {
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(exts);
        resolver.resolve_all(exts).unwrap()
    }

    #[cfg(feature = "parse")]
    #[test]
    fn store_indexes_updates_and_prunes_trigrams_by_generation() {
        let store = crate::Store::open_in_memory().unwrap();
        let ext1 = make_extraction(
            "src/auth/token_service.rs",
            &[(
                "verify_bearer_token",
                "src/auth/token_service.rs::verify_bearer_token",
            )],
            &[("auth.token.expired", 12)],
        );
        let res = resolve_empty(std::slice::from_ref(&ext1));
        let analysis = devmap_analyze::analyze(std::slice::from_ref(&ext1), &res);
        let gen1 = store
            .save_generation(std::slice::from_ref(&ext1), &res, &analysis)
            .unwrap();

        let sym_hits = store
            .fuzzy_candidates(TrigramKind::Symbol, "verify_berer_token", 5)
            .unwrap();
        assert!(
            sym_hits.iter().any(|c| c.value == "verify_bearer_token"),
            "expected symbol candidate, got {sym_hits:?}"
        );

        let path_hits = store
            .fuzzy_candidates(TrigramKind::Path, "src/auth/tokn_service.rs", 5)
            .unwrap();
        assert!(
            path_hits
                .iter()
                .any(|c| c.value == "src/auth/token_service.rs"),
            "expected path candidate, got {path_hits:?}"
        );

        let lit_hits = store
            .fuzzy_candidates(TrigramKind::Literal, "auth.tokn.expired", 5)
            .unwrap();
        assert!(
            lit_hits.iter().any(|c| c.value == "auth.token.expired"),
            "expected literal candidate, got {lit_hits:?}"
        );

        // Second generation replaces the file with a renamed symbol and literal.
        let ext2 = make_extraction(
            "src/auth/session_service.rs",
            &[(
                "validate_session_cookie",
                "src/auth/session_service.rs::validate_session_cookie",
            )],
            &[("auth.session.revoked", 20)],
        );
        let res2 = resolve_empty(std::slice::from_ref(&ext2));
        let analysis2 = devmap_analyze::analyze(std::slice::from_ref(&ext2), &res2);
        let gen2 = store
            .save_generation(std::slice::from_ref(&ext2), &res2, &analysis2)
            .unwrap();
        assert!(gen2 > gen1);

        // Latest generation must not suggest gen1-only symbols.
        let stale_hits = store
            .fuzzy_candidates(TrigramKind::Symbol, "verify_bearer_token", 5)
            .unwrap();
        assert!(
            !stale_hits.iter().any(|c| c.value == "verify_bearer_token"),
            "stale gen1 symbol leaked into gen2 lookup: {stale_hits:?}"
        );

        // Pruning old generations cleans up orphaned trigram rows.
        store.prune_generations_except_latest(1).unwrap();
        let conn = store.conn_for_test();
        let orphan_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM trigram_terms WHERE value = 'verify_bearer_token'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(orphan_count, 0, "orphaned trigram term should be pruned");
    }

    #[cfg(feature = "parse")]
    #[test]
    fn secret_path_and_withheld_literals_are_never_indexed() {
        let store = crate::Store::open_in_memory().unwrap();
        let secret_ext = make_extraction(
            ".env.production",
            &[("env_config", ".env.production::env_config")],
            &[("sk_live_super_secret_token_999", 1)],
        );
        let normal_ext = make_extraction(
            "src/config.rs",
            &[("load_runtime_config", "src/config.rs::load_runtime_config")],
            &[(WITHHELD_LITERAL_VALUE, 5), ("runtime.config.loaded", 8)],
        );
        let exts = [secret_ext, normal_ext];
        let res = resolve_empty(&exts);
        let analysis = devmap_analyze::analyze(&exts, &res);
        store.save_generation(&exts, &res, &analysis).unwrap();

        let secret_hits = store
            .fuzzy_candidates(TrigramKind::Literal, "sk_live_super_secret_token", 5)
            .unwrap();
        assert!(
            secret_hits.is_empty(),
            "secret-path literal must never be indexed: {secret_hits:?}"
        );

        let withheld_hits = store
            .fuzzy_candidates(TrigramKind::Literal, WITHHELD_LITERAL_VALUE, 5)
            .unwrap();
        assert!(
            withheld_hits.is_empty(),
            "withheld sentinel must never be indexed: {withheld_hits:?}"
        );

        let normal_hits = store
            .fuzzy_candidates(TrigramKind::Literal, "runtime.confg.loaded", 5)
            .unwrap();
        assert!(
            normal_hits
                .iter()
                .any(|c| c.value == "runtime.config.loaded"),
            "non-secret literal should still be indexed: {normal_hits:?}"
        );

        // Donor seeding strips literal trigrams while keeping symbols and paths.
        let staged_path =
            std::env::temp_dir().join(format!("devmap-trigram-seed-{}.sqlite", std::process::id()));
        let _ = std::fs::remove_file(&staged_path);
        {
            let file_store = crate::Store::open(&staged_path).unwrap();
            file_store.save_generation(&exts, &res, &analysis).unwrap();
        }
        crate::seed::strip_staged_literals(&staged_path).unwrap();
        let stripped = crate::Store::open_read_only(&staged_path).unwrap();
        let after_strip_lit = stripped
            .fuzzy_candidates(TrigramKind::Literal, "runtime.config.loaded", 5)
            .unwrap();
        assert!(
            after_strip_lit.is_empty(),
            "stripped donor store must have no literal trigrams: {after_strip_lit:?}"
        );
        let after_strip_sym = stripped
            .fuzzy_candidates(TrigramKind::Symbol, "load_runtime_confg", 5)
            .unwrap();
        assert!(
            after_strip_sym
                .iter()
                .any(|c| c.value == "load_runtime_config"),
            "stripped donor store must keep symbol trigrams: {after_strip_sym:?}"
        );
        drop(stripped);
        let _ = std::fs::remove_file(&staged_path);
    }

    #[cfg(feature = "parse")]
    #[test]
    fn older_db_without_trigram_tables_degrades_gracefully_and_v40_migration_backfills() {
        let store = crate::Store::open_in_memory().unwrap();
        let ext = make_extraction(
            "src/payments/invoice_builder.rs",
            &[(
                "build_invoice_pdf",
                "src/payments/invoice_builder.rs::build_invoice_pdf",
            )],
            &[("invoice.pdf.generated", 14)],
        );
        let secret_ext = make_extraction(".env.local", &[], &[("super_secret_billing_key", 1)]);
        let exts = [ext, secret_ext];
        let res = resolve_empty(&exts);
        let analysis = devmap_analyze::analyze(&exts, &res);
        store.save_generation(&exts, &res, &analysis).unwrap();

        // Simulate a pre-v40 DB by dropping the trigram tables.
        {
            let conn = store.conn_for_test();
            conn.execute_batch(
                "DROP TABLE payload_trigram_terms;
                 DROP TABLE trigram_postings;
                 DROP TABLE trigram_terms;",
            )
            .unwrap();
        }

        // Lookup on a pre-v40 DB must return Ok(vec![]) rather than failing.
        let degraded = store
            .fuzzy_candidates(TrigramKind::Symbol, "build_invoce_pdf", 5)
            .unwrap();
        assert!(degraded.is_empty());

        // Running v40 migration backfills existing payloads and skips secret-path literals.
        {
            let conn = store.conn_for_test();
            crate::Store::migrate_to_v40(&conn).unwrap();
        }
        let sym_hits = store
            .fuzzy_candidates(TrigramKind::Symbol, "build_invoce_pdf", 5)
            .unwrap();
        assert!(
            sym_hits.iter().any(|c| c.value == "build_invoice_pdf"),
            "backfill should index existing symbols: {sym_hits:?}"
        );
        let lit_hits = store
            .fuzzy_candidates(TrigramKind::Literal, "invoice.pdf.generatd", 5)
            .unwrap();
        assert!(
            lit_hits.iter().any(|c| c.value == "invoice.pdf.generated"),
            "backfill should index non-secret literals: {lit_hits:?}"
        );
        let secret_hits = store
            .fuzzy_candidates(TrigramKind::Literal, "super_secret_billing_key", 5)
            .unwrap();
        assert!(
            secret_hits.is_empty(),
            "backfill must skip secret-path literals: {secret_hits:?}"
        );
    }

    #[cfg(feature = "parse")]
    #[test]
    fn fuzzy_lookup_stays_fast_on_large_corpus() {
        let store = crate::Store::open_in_memory().unwrap();
        let mut symbols = Vec::with_capacity(5_000);
        for i in 0..5_000 {
            symbols.push((
                format!("handler_service_endpoint_{i:04}"),
                format!("src/handlers.rs::handler_service_endpoint_{i:04}"),
            ));
        }
        symbols.push((
            "reconcile_payment_ledger".to_string(),
            "src/handlers.rs::reconcile_payment_ledger".to_string(),
        ));
        let sym_refs: Vec<(&str, &str)> = symbols
            .iter()
            .map(|(n, q)| (n.as_str(), q.as_str()))
            .collect();
        let ext = make_extraction("src/handlers.rs", &sym_refs, &[]);
        let res = resolve_empty(std::slice::from_ref(&ext));
        let analysis = devmap_analyze::analyze(std::slice::from_ref(&ext), &res);
        store
            .save_generation(std::slice::from_ref(&ext), &res, &analysis)
            .unwrap();

        let start = std::time::Instant::now();
        let hits = store
            .fuzzy_candidates(TrigramKind::Symbol, "reconcile_paymnt_ledger", 5)
            .unwrap();
        let elapsed = start.elapsed();
        assert!(
            hits.first().map(|c| c.value.as_str()) == Some("reconcile_payment_ledger"),
            "expected top hit reconcile_payment_ledger, got {hits:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "fuzzy lookup took too long: {elapsed:?}"
        );
    }
}
