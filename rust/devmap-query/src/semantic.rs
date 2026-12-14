//! TF-IDF ranking over symbol names, computed at query time.
//!
//! Nothing is stored. The vocabulary, the document frequencies and the vectors
//! are all derivable from `generation_nodes`, which the store already holds, so
//! precomputing them would put a second copy of a derived fact in the database —
//! one that has to be rebuilt in step with the symbols, and that is stale
//! whenever it was not. The Python implementation this replaces carried exactly
//! that machinery: an `symbol_embedding_idf` table, a build step, a generation
//! stamp, and a `stale_rows_skipped` counter for when they disagreed.
//!
//! The cost of computing instead of storing is one pass over the symbol names
//! per query. On this repository that is ~14,500 names, and it is not close to
//! being the expensive part of a query.
//!
//! This ranks *names*, not source text. It finds `LLMCache` for "llm cache" and
//! `compute_freshness` for "freshness computation"; it will not find a function
//! whose body is about caching but whose name says nothing about it. That limit
//! is a property of the corpus being indexed, and it is stated rather than
//! implied by calling the feature "semantic".

use std::collections::HashMap;

use crate::cancel::{Cancel, QueryCancelled};

/// Split an identifier into lowercase terms on camelCase and non-alphanumerics.
///
/// Delegates to [`devmap_store::ask_fts::tokenize`] so index-time FTS5
/// population and query-time tokenization share one implementation.
pub fn tokenize(text: &str) -> Vec<String> {
    devmap_store::ask_fts::tokenize(text)
}

/// Core tokenizer shared by [`tokenize`] and [`SemanticIndex`] construction.
/// Reuses `chars` and `current` scratch buffers across documents to avoid
/// per-document heap allocations while emitting the exact same lowercase terms
/// with length > 1 char.
fn for_each_token(
    text: &str,
    chars: &mut Vec<char>,
    current: &mut String,
    mut emit: impl FnMut(&str),
) {
    chars.clear();
    chars.extend(text.chars());
    current.clear();

    let flush = |buf: &mut String, emit: &mut dyn FnMut(&str)| {
        if !buf.is_empty() {
            // Single characters are dropped: `a`, `x`, `i` appear everywhere and
            // separate nothing.
            if buf.chars().count() > 1 {
                emit(buf.as_str());
            }
            buf.clear();
        }
    };

    for index in 0..chars.len() {
        let ch = chars[index];
        if !ch.is_alphanumeric() {
            flush(current, &mut emit);
            continue;
        }
        let previous_was_upper = index > 0 && chars[index - 1].is_uppercase();
        let next_is_lower = chars.get(index + 1).is_some_and(|next| next.is_lowercase());

        // Two boundaries, and the second is the one that matters. A
        // lower-to-upper transition ends a word (`computeFreshness`). Inside a
        // run of capitals, the boundary is *before the last one* when a
        // lowercase follows: `LLMCache` is `llm` + `cache`, and
        // `parseHTTPResponse` is `parse` + `http` + `response`. Without that
        // second rule an acronym swallows the word after it, which is how
        // `LLMCache` became the single term `llmcache` and stopped matching a
        // query for "llm cache".
        let starts_new_word =
            ch.is_uppercase() && !current.is_empty() && (!previous_was_upper || next_is_lower);
        if starts_new_word {
            flush(current, &mut emit);
        }
        current.extend(ch.to_lowercase());
    }
    flush(current, &mut emit);
}

/// A scored corpus of symbol names (and optionally docstrings), stored in a
/// compact interned CSR representation so an 87k-symbol corpus occupies ~10 MiB
/// instead of hundreds of MiB of per-document `HashMap<String, f32>` tables.
pub struct SemanticIndex {
    /// Interned vocabulary mapping each unique lowercase term to its `u32` ID.
    vocab: HashMap<String, u32>,
    /// Smoothed inverse document frequency per term ID (`idf.len() == vocab.len()`).
    idf: Vec<f32>,
    /// CSR offsets into `doc_terms` and `doc_weights` (`offsets.len() == num_docs + 1`).
    offsets: Vec<u32>,
    /// Interned term IDs, sorted ascending within each document's slice.
    doc_terms: Vec<u32>,
    /// Unit-normalised TF-IDF weights parallel to `doc_terms`.
    doc_weights: Vec<f32>,
}

impl SemanticIndex {
    /// Build over one text per symbol. Two passes: document frequency, then
    /// weights, because IDF is a property of the corpus and cannot be known
    /// while the first document is still being read.
    ///
    /// `cancel` is consulted in every pass. This is the longest loop in the
    /// query engine — it tokenizes and vectorises the *whole* corpus, tens of
    /// thousands of names on a real repository — so a caller that has already
    /// been answered with a timeout must be able to stop it here rather than
    /// pay for it to finish on a blocking-pool thread nobody is reading.
    pub fn build(texts: &[String], cancel: &Cancel) -> Result<Self, QueryCancelled> {
        Self::build_from_segments(
            texts.len(),
            texts.iter().map(|t| [t.as_str(), "", ""]),
            cancel,
        )
    }

    /// Build directly over `(name, qualified_name, docstring)` triples without
    /// allocating an intermediate `Vec<String>` of concatenated seed texts.
    /// Produces the exact same index as [`Self::build`] over [`crate::ask::seed_text`].
    pub fn build_for_symbols(
        symbols: &[devmap_store::StoredSymbol],
        cancel: &Cancel,
    ) -> Result<Self, QueryCancelled> {
        Self::build_from_segments(
            symbols.len(),
            symbols.iter().map(|s| {
                let doc = s
                    .docstring
                    .as_deref()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .unwrap_or("");
                [s.name.as_str(), s.qualified_name.as_str(), doc]
            }),
            cancel,
        )
    }

    /// Build directly over `(name, qualified_name)` pairs without allocating an
    /// intermediate `Vec<String>` of concatenated texts. Produces the exact same
    /// index as [`Self::build`] over `format!("{} {}", s.name, s.qualified_name)`.
    pub fn build_for_symbol_names(
        symbols: &[devmap_store::StoredSymbol],
        cancel: &Cancel,
    ) -> Result<Self, QueryCancelled> {
        Self::build_from_segments(
            symbols.len(),
            symbols
                .iter()
                .map(|s| [s.name.as_str(), s.qualified_name.as_str(), ""]),
            cancel,
        )
    }

    fn build_from_segments<'a>(
        num_docs: usize,
        corpus: impl Iterator<Item = [&'a str; 3]>,
        cancel: &Cancel,
    ) -> Result<Self, QueryCancelled> {
        let mut vocab: HashMap<String, u32> = HashMap::new();
        let mut df: Vec<u32> = Vec::new();
        let mut offsets: Vec<u32> = Vec::with_capacity(num_docs + 1);
        offsets.push(0);
        let mut doc_terms: Vec<u32> = Vec::with_capacity(num_docs.saturating_mul(8));
        let mut doc_weights: Vec<f32> = Vec::with_capacity(num_docs.saturating_mul(8));

        let mut chars: Vec<char> = Vec::new();
        let mut current = String::new();
        let mut doc_ids: Vec<u32> = Vec::new();

        for (index, segments) in corpus.enumerate() {
            cancel.check_every(index)?;
            doc_ids.clear();
            for segment in segments {
                if segment.is_empty() {
                    continue;
                }
                for_each_token(segment, &mut chars, &mut current, |term| {
                    let id = if let Some(&existing) = vocab.get(term) {
                        existing
                    } else {
                        let next_id = df.len() as u32;
                        vocab.insert(term.to_string(), next_id);
                        df.push(0);
                        next_id
                    };
                    doc_ids.push(id);
                });
            }
            if !doc_ids.is_empty() {
                doc_ids.sort_unstable();
                let mut i = 0;
                while i < doc_ids.len() {
                    let term_id = doc_ids[i];
                    let mut j = i + 1;
                    while j < doc_ids.len() && doc_ids[j] == term_id {
                        j += 1;
                    }
                    let count = (j - i) as u32;
                    df[term_id as usize] += 1;
                    doc_terms.push(term_id);
                    // Sub-linear term frequency: `1 + ln(count)`.
                    doc_weights.push(1.0 + (count as f32).ln());
                    i = j;
                }
            }
            offsets.push(doc_terms.len() as u32);
        }

        let total = num_docs as f32;
        // Smoothed, so a term appearing in every document gets a small positive
        // weight rather than exactly zero. An unsmoothed IDF makes a query made
        // entirely of common terms score every document at zero, and a ranking
        // where everything ties is indistinguishable from no ranking at all.
        let idf: Vec<f32> = df
            .into_iter()
            .map(|count| ((total + 1.0) / (count as f32 + 1.0)).ln() + 1.0)
            .collect();

        for doc_idx in 0..num_docs {
            cancel.check_every(doc_idx)?;
            let start = offsets[doc_idx] as usize;
            let end = offsets[doc_idx + 1] as usize;
            let mut norm_sq = 0.0f32;
            for k in start..end {
                let term_id = doc_terms[k] as usize;
                let weight = doc_weights[k] * idf[term_id];
                doc_weights[k] = weight;
                norm_sq += weight * weight;
            }
            let norm = norm_sq.sqrt();
            if norm > 0.0 {
                for weight in &mut doc_weights[start..end] {
                    *weight /= norm;
                }
            }
        }

        doc_terms.shrink_to_fit();
        doc_weights.shrink_to_fit();

        Ok(Self {
            vocab,
            idf,
            offsets,
            doc_terms,
            doc_weights,
        })
    }

    /// Cosine similarity of `query` against every document, as
    /// `(document index, score)` for documents that score above zero.
    ///
    /// Zero-scoring documents are omitted rather than returned with a score of
    /// zero: a symbol sharing no term with the query is not a weak match, it is
    /// not a match, and padding a ranked list with them turns "nothing matched"
    /// into a page of results.
    pub fn score(&self, query: &str, cancel: &Cancel) -> Result<Vec<(usize, f32)>, QueryCancelled> {
        self.score_terms(&tokenize(query), cancel)
    }

    /// [`Self::score`] over terms the caller already chose — `ask` drops the
    /// words a question is phrased in before scoring (see
    /// [`crate::ask::question_terms`]).
    pub fn score_terms(
        &self,
        terms: &[String],
        cancel: &Cancel,
    ) -> Result<Vec<(usize, f32)>, QueryCancelled> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let mut counts: HashMap<&str, u32> = HashMap::new();
        for term in terms {
            *counts.entry(term.as_str()).or_default() += 1;
        }
        let mut query_vector: Vec<(u32, f32)> = Vec::with_capacity(counts.len());
        let mut norm_sq = 0.0f32;
        for (term, count) in counts {
            let tf = 1.0 + (count as f32).ln();
            if let Some(&term_id) = self.vocab.get(term) {
                let weight = tf * self.idf[term_id as usize];
                norm_sq += weight * weight;
                query_vector.push((term_id, weight));
            } else {
                // Unseen query terms still contribute `tf * 1.0` to the query
                // norm, preserving exact cosine similarity with the previous
                // HashMap implementation.
                norm_sq += tf * tf;
            }
        }
        if query_vector.is_empty() {
            return Ok(Vec::new());
        }
        let norm = norm_sq.sqrt();
        if norm > 0.0 {
            for (_, weight) in &mut query_vector {
                *weight /= norm;
            }
        }
        query_vector.sort_unstable_by_key(|&(term_id, _)| term_id);
        let q_min = query_vector[0].0;
        let q_max = query_vector[query_vector.len() - 1].0;

        let num_docs = self.offsets.len().saturating_sub(1);
        let mut scored: Vec<(usize, f32)> = Vec::new();
        for index in 0..num_docs {
            cancel.check_every(index)?;
            let start = self.offsets[index] as usize;
            let end = self.offsets[index + 1] as usize;
            if start == end {
                continue;
            }
            let d_terms = &self.doc_terms[start..end];
            if q_min > d_terms[d_terms.len() - 1] || q_max < d_terms[0] {
                continue;
            }
            let mut score = 0.0f32;
            for &(q_id, q_weight) in &query_vector {
                if let Ok(pos) = d_terms.binary_search(&q_id) {
                    score += self.doc_weights[start + pos] * q_weight;
                }
            }
            if score > 0.0 {
                scored.push((index, score));
            }
        }
        // Descending score, then ascending index, so equal scores keep corpus
        // order and the ranking is identical across runs.
        scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.0.cmp(&b.0))
        });
        Ok(scored)
    }

    /// How well the best of the first `hits` documents covers `query`, as a
    /// disclosure for the response — or `None` when there is nothing to say.
    ///
    /// Cosine similarity ranks, but it does not say whether *any* hit answers
    /// the question: a page where every name shares exactly one word with a
    /// six-word query is ranked just as confidently as a page of answers. Two
    /// facts separate them, and both are cheap here because the vocabulary is
    /// already built:
    ///
    /// - **absent terms** — a query term no indexed name or docstring contains
    ///   at all, so nothing on the page can be about it (`unmount` when the
    ///   index holds names and the behaviour lives in bodies);
    /// - **weak match** — no hit among the first `hits` carries more than one
    ///   of the query's terms that the corpus does contain.
    ///
    /// Function words (`in`, `after`, `the`) are left out of both counts: they
    /// are in the query because it is a sentence, not because the asker wants a
    /// symbol named after them.
    pub fn coverage_note(&self, query: &str, hits: &[usize]) -> Option<String> {
        let terms = coverage_note_terms(query);
        if terms.is_empty() {
            return None;
        }
        let (present, absent): (Vec<&String>, Vec<&String>) = terms
            .iter()
            .partition(|term| self.vocab.contains_key(term.as_str()));
        let present_ids: Vec<u32> = present
            .iter()
            .filter_map(|term| self.vocab.get(term.as_str()).copied())
            .collect();
        let num_docs = self.offsets.len().saturating_sub(1);
        let best = hits
            .iter()
            .filter(|&&index| index < num_docs)
            .map(|&index| {
                let start = self.offsets[index] as usize;
                let end = self.offsets[index + 1] as usize;
                let d_terms = &self.doc_terms[start..end];
                present_ids
                    .iter()
                    .filter(|id| d_terms.binary_search(id).is_ok())
                    .count()
            })
            .max()
            .unwrap_or(0);
        coverage_note_from_parts(&terms, &present, &absent, best, hits.len())
    }
}

/// Sorted, deduplicated non-stopword terms of `query` used for coverage
/// disclosures.
pub fn coverage_note_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = tokenize(query)
        .into_iter()
        .filter(|term| !STOPWORDS.contains(&term.as_str()))
        .collect();
    terms.sort_unstable();
    terms.dedup();
    terms
}

/// Format the absent-term and weak-match disclosure from precomputed term
/// presence and best-hit coverage counts.
pub fn coverage_note_from_parts(
    terms: &[String],
    present: &[&String],
    absent: &[&String],
    best: usize,
    hit_count: usize,
) -> Option<String> {
    if terms.is_empty() {
        return None;
    }
    let weak = present.len() >= 2 && best <= 1;
    // The note rides `walk_incomplete`, which the session ledger counts as
    // an index-health signal. It must stay rare: a question with one
    // unfamiliar word and a hit covering the rest is answered, and saying
    // otherwise on every sentence-shaped query would drown the signal.
    // Absent terms are named only when the answer is weak anyway, or when
    // they are at least half of what was asked.
    let mostly_absent = !absent.is_empty() && absent.len() * 2 >= terms.len();
    let mut notes = Vec::new();
    if !absent.is_empty() && (weak || mostly_absent) {
        let listed: Vec<&str> = absent.iter().map(|term| term.as_str()).collect();
        notes.push(format!(
            "the index contains none of the terms {}; it holds names and \
             docstrings, not bodies, so a behaviour named only in code bodies \
             is not findable here",
            listed.join(", ")
        ));
    }
    if weak {
        let listed: Vec<&str> = present.iter().map(|term| term.as_str()).collect();
        notes.push(format!(
            "weak match: no hit among the first {} matches more than one \
             of the terms {}; these are single-word coincidences, not \
             answers — narrow the question to a name, or read the code \
             the hits do not cover",
            hit_count,
            listed.join(", ")
        ));
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

/// Words a plain-language question carries for grammar, never as the name of
/// what it is looking for. Used only by [`SemanticIndex::coverage_note`];
/// scoring keeps every term and lets IDF weigh it.
const STOPWORDS: &[&str] = &[
    "about", "after", "an", "and", "any", "are", "as", "at", "be", "before", "by", "can", "does",
    "do", "for", "from", "how", "if", "in", "into", "is", "it", "its", "not", "of", "on", "or",
    "over", "so", "that", "the", "then", "there", "this", "to", "under", "up", "via", "what",
    "when", "where", "which", "while", "who", "why", "with",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_split_on_case_and_separators() {
        assert_eq!(tokenize("computeFreshness"), vec!["compute", "freshness"]);
        assert_eq!(tokenize("compute_freshness"), vec!["compute", "freshness"]);
        assert_eq!(tokenize("ComputeFreshness"), vec!["compute", "freshness"]);
        assert_eq!(
            tokenize("src/devcouncil/llm/cache.py::LLMCache"),
            vec!["src", "devcouncil", "llm", "cache", "py", "llm", "cache"]
        );
    }

    /// A run of capitals is one word. `parseHTTPResponse` is three terms, not
    /// six — splitting every capital turns acronyms into single letters, which
    /// the length filter then discards entirely.
    #[test]
    fn acronyms_survive_tokenization() {
        assert_eq!(
            tokenize("parseHTTPResponse"),
            vec!["parse", "http", "response"]
        );
        assert_eq!(tokenize("utf8Decoder"), vec!["utf8", "decoder"]);
    }

    #[test]
    fn single_characters_are_dropped() {
        // `a`, `x`, `i` carry no signal and appear everywhere.
        assert_eq!(tokenize("a_b_compute"), vec!["compute"]);
    }

    /// The property that makes this worth having: a match on terms the name
    /// contains in a different form or order than the query.
    #[test]
    fn ranks_a_name_the_query_does_not_literally_contain() {
        let corpus: Vec<String> = vec![
            "computeFreshness compute freshness".into(),
            "unrelatedHelper parse tokens".into(),
            "writeGraph serialize output".into(),
        ];
        let index = SemanticIndex::build(&corpus, &Cancel::new()).unwrap();
        let scored = index
            .score("freshness computation", &Cancel::new())
            .unwrap();
        assert!(!scored.is_empty(), "the query matched nothing");
        assert_eq!(
            scored[0].0, 0,
            "the freshness symbol did not rank first: {scored:?}"
        );
    }

    /// "Nothing matched" must be an answer, not a page of zeroes.
    #[test]
    fn a_query_sharing_no_term_scores_nothing() {
        let corpus: Vec<String> = vec!["alpha beta".into(), "gamma delta".into()];
        let index = SemanticIndex::build(&corpus, &Cancel::new()).unwrap();
        assert!(index
            .score("zebra quokka", &Cancel::new())
            .unwrap()
            .is_empty());
        assert!(index.score("", &Cancel::new()).unwrap().is_empty());
    }

    /// A term in every document still contributes. Unsmoothed IDF would make
    /// this query score every document at exactly zero, and a ranking where
    /// everything ties cannot be told from no ranking at all.
    #[test]
    fn a_term_common_to_every_document_still_ranks() {
        let corpus: Vec<String> = vec![
            "cache read".into(),
            "cache write".into(),
            "cache evict".into(),
        ];
        let index = SemanticIndex::build(&corpus, &Cancel::new()).unwrap();
        let scored = index.score("cache", &Cancel::new()).unwrap();
        assert_eq!(
            scored.len(),
            3,
            "a universal term scored nothing: {scored:?}"
        );
        assert!(scored.iter().all(|(_, score)| *score > 0.0));
    }

    #[test]
    fn ranking_is_stable_across_runs() {
        let corpus: Vec<String> = (0..50)
            .map(|i| format!("symbol{i} cache handler"))
            .collect();
        let index = SemanticIndex::build(&corpus, &Cancel::new()).unwrap();
        let first = index.score("cache handler", &Cancel::new()).unwrap();
        let second = index.score("cache handler", &Cancel::new()).unwrap();
        assert_eq!(first, second);
        // Ties break on corpus order, so the sequence is total.
        let positions: Vec<usize> = first.iter().map(|(i, _)| *i).collect();
        let mut sorted = positions.clone();
        sorted.sort_unstable();
        assert_eq!(positions, sorted, "equal scores did not keep corpus order");
    }

    #[test]
    fn scores_are_bounded_by_cosine() {
        let corpus: Vec<String> = vec!["exact match here".into(), "something else".into()];
        let index = SemanticIndex::build(&corpus, &Cancel::new()).unwrap();
        for (_, score) in index.score("exact match here", &Cancel::new()).unwrap() {
            assert!(
                (0.0..=1.0001).contains(&score),
                "cosine similarity out of range: {score}"
            );
        }
    }

    #[test]
    fn build_for_symbols_matches_seed_text_build_and_coverage_note() {
        let symbols = vec![
            devmap_store::StoredSymbol {
                name: "computeFreshness".into(),
                qualified_name: "src/cache.rs::computeFreshness".into(),
                kind: "Function".into(),
                path: "src/cache.rs".into(),
                span_start: 0,
                span_end: 10,
                is_exported: true,
                content_hash: 1,
                docstring: Some("  Recomputes stale cache entries on demand.  ".into()),
            },
            devmap_store::StoredSymbol {
                name: "evictExpired".into(),
                qualified_name: "src/cache.rs::evictExpired".into(),
                kind: "Function".into(),
                path: "src/cache.rs".into(),
                span_start: 11,
                span_end: 20,
                is_exported: false,
                content_hash: 1,
                docstring: Some("   ".into()),
            },
            devmap_store::StoredSymbol {
                name: "parseHTTPResponse".into(),
                qualified_name: "src/http.rs::parseHTTPResponse".into(),
                kind: "Function".into(),
                path: "src/http.rs".into(),
                span_start: 0,
                span_end: 15,
                is_exported: true,
                content_hash: 2,
                docstring: None,
            },
        ];
        let seed_texts: Vec<String> = symbols
            .iter()
            .map(|s| crate::ask::seed_text(&s.name, &s.qualified_name, s.docstring.as_deref()))
            .collect();

        let from_texts = SemanticIndex::build(&seed_texts, &Cancel::new()).unwrap();
        let from_symbols = SemanticIndex::build_for_symbols(&symbols, &Cancel::new()).unwrap();

        for query in [
            "stale cache entries",
            "stale cache nonexistentterm",
            "http response parser",
            "completely absent words",
        ] {
            let a = from_texts.score(query, &Cancel::new()).unwrap();
            let b = from_symbols.score(query, &Cancel::new()).unwrap();
            assert_eq!(a.len(), b.len(), "result count mismatch for {query:?}");
            for ((ia, sa), (ib, sb)) in a.iter().zip(b.iter()) {
                assert_eq!(ia, ib, "rank order mismatch for {query:?}");
                assert!(
                    (sa - sb).abs() < 1e-6,
                    "score mismatch for {query:?}: {sa} vs {sb}"
                );
            }
            let head: Vec<usize> = a.iter().map(|(i, _)| *i).collect();
            assert_eq!(
                from_texts.coverage_note(query, &head),
                from_symbols.coverage_note(query, &head),
                "coverage_note mismatch for {query:?}"
            );
        }
    }
}
