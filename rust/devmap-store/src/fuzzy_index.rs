//! Lazy trigram and identifier-token inverted index over a generation's
//! deduplicated symbol and file tables.
//!
//! Built on the first symbol-miss recovery lookup and cached inside
//! [`crate::GenerationEdges`] via [`std::sync::OnceLock`], so indexed-hit
//! queries pay zero memory or CPU cost and warm misses resolve candidate
//! shortlists in sub-millisecond time without scanning the full graph.

use std::collections::HashMap;
use std::sync::Arc;

/// Default maximum number of candidate symbol ranks returned by
/// [`crate::GenerationEdges::fuzzy_symbol_candidates`].
pub const FUZZY_CANDIDATE_LIMIT: usize = 64;

/// Maximum posting list length for a single symbol trigram. Trigrams occurring
/// in more symbols than this (e.g. `src`, `ing`, `::`, `get`) are dropped to
/// bound RAM growth and query-time intersection cost.
const MAX_SYMBOL_TRIGRAM_POSTINGS: usize = 2048;

/// Maximum posting list length for a single symbol identifier token.
const MAX_SYMBOL_TOKEN_POSTINGS: usize = 2048;

/// Maximum posting list length for a single file trigram.
const MAX_FILE_TRIGRAM_POSTINGS: usize = 1024;

/// Maximum posting list length for a single file path token.
const MAX_FILE_TOKEN_POSTINGS: usize = 1024;

/// Maximum number of query trigrams intersected per lookup (prioritizing the
/// rarest posting lists first).
const MAX_QUERY_TRIGRAMS: usize = 64;

/// Maximum number of query tokens intersected per lookup.
const MAX_QUERY_TOKENS: usize = 16;

/// Score weight for a matched trigram during candidate shortlisting.
const TRIGRAM_WEIGHT: u32 = 1;

/// Score weight for a matched identifier token during candidate shortlisting.
const TOKEN_WEIGHT: u32 = 3;

/// Compact inverted index mapping lowercase ASCII trigrams and identifier
/// tokens to dense `u32` symbol ranks and file ranks in [`crate::GenerationEdges`].
pub struct SymbolFuzzyIndex {
    symbol_trigrams: HashMap<u32, Vec<u32>>,
    symbol_tokens: HashMap<Box<str>, Vec<u32>>,
    file_trigrams: HashMap<u32, Vec<u32>>,
    file_tokens: HashMap<Box<str>, Vec<u32>>,
}

impl std::fmt::Debug for SymbolFuzzyIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SymbolFuzzyIndex")
            .field("symbol_trigrams", &self.symbol_trigrams.len())
            .field("symbol_tokens", &self.symbol_tokens.len())
            .field("file_trigrams", &self.file_trigrams.len())
            .field("file_tokens", &self.file_tokens.len())
            .finish()
    }
}

/// Pack 3 lowercase ASCII bytes into a `u32` trigram key.
#[inline]
fn pack_trigram(b0: u8, b1: u8, b2: u8) -> u32 {
    (u32::from(b0) << 16) | (u32::from(b1) << 8) | u32::from(b2)
}

/// Extract sorted, deduplicated lowercase ASCII trigrams from `input` into `out`,
/// reusing `lower_buf` to avoid per-item allocations.
fn extract_trigrams(input: &str, lower_buf: &mut Vec<u8>, out: &mut Vec<u32>) {
    lower_buf.clear();
    lower_buf.extend(input.bytes().map(|b| b.to_ascii_lowercase()));
    out.clear();
    if lower_buf.len() < 3 {
        return;
    }
    for window in lower_buf.windows(3) {
        out.push(pack_trigram(window[0], window[1], window[2]));
    }
    out.sort_unstable();
    out.dedup();
}

/// Split `input` into lowercase ASCII alphanumeric identifier tokens (splitting
/// on punctuation and camelCase boundaries) and invoke `on_token` once per
/// distinct token.
fn for_each_unique_token(
    input: &str,
    token_buf: &mut String,
    seen_ranges: &mut Vec<String>,
    mut on_token: impl FnMut(&str),
) {
    seen_ranges.clear();
    token_buf.clear();
    let mut prev_lower = false;

    for ch in input.chars() {
        if !ch.is_ascii_alphanumeric() {
            if !token_buf.is_empty() {
                seen_ranges.push(std::mem::take(token_buf));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower && !token_buf.is_empty() {
            seen_ranges.push(std::mem::take(token_buf));
        }
        token_buf.push(ch.to_ascii_lowercase());
        prev_lower = ch.is_ascii_lowercase();
    }
    if !token_buf.is_empty() {
        seen_ranges.push(std::mem::take(token_buf));
    }

    seen_ranges.sort_unstable();
    seen_ranges.dedup();
    for token in seen_ranges.iter() {
        on_token(token.as_str());
    }
}

/// Insert `rank` into `postings[key]`, tombstoning with an empty `Vec` once
/// the posting list exceeds `max_len` so ultra-common keys are dropped.
#[inline]
fn push_trigram_posting(
    postings: &mut HashMap<u32, Vec<u32>>,
    key: u32,
    rank: u32,
    max_len: usize,
) {
    match postings.get_mut(&key) {
        Some(list) => {
            if list.is_empty() {
                // Already tombstoned as ultra-common.
                return;
            }
            if list.len() >= max_len {
                // Drop ultra-common trigram and free its buffer.
                *list = Vec::new();
            } else {
                list.push(rank);
            }
        }
        None => {
            postings.insert(key, vec![rank]);
        }
    }
}

/// Insert `rank` into `postings[token]`, tombstoning with an empty `Vec` once
/// the posting list exceeds `max_len`.
#[inline]
fn push_token_posting(
    postings: &mut HashMap<Box<str>, Vec<u32>>,
    token: &str,
    rank: u32,
    max_len: usize,
) {
    if let Some(list) = postings.get_mut(token) {
        if list.is_empty() {
            return;
        }
        if list.len() >= max_len {
            *list = Vec::new();
        } else {
            list.push(rank);
        }
    } else {
        postings.insert(Box::from(token), vec![rank]);
    }
}

/// Extract the bare symbol tail (after `::` or `.`).
pub(crate) fn bare_symbol(name: &str) -> &str {
    let after_colons = name.rsplit("::").next().unwrap_or(name);
    after_colons.rsplit('.').next().unwrap_or(after_colons)
}

impl SymbolFuzzyIndex {
    /// Build a [`SymbolFuzzyIndex`] from the generation's deduplicated symbol
    /// and file tables, invoking `check_cancel(step)` periodically starting at
    /// `step = 0` so cancelled requests abort promptly.
    pub(crate) fn build<E>(
        symbols: &[Arc<str>],
        files: &[Arc<str>],
        check_cancel: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut symbol_trigrams: HashMap<u32, Vec<u32>> =
            HashMap::with_capacity(symbols.len().min(65_536));
        let mut symbol_tokens: HashMap<Box<str>, Vec<u32>> =
            HashMap::with_capacity(symbols.len().min(65_536));
        let mut file_trigrams: HashMap<u32, Vec<u32>> =
            HashMap::with_capacity(files.len().min(16_384));
        let mut file_tokens: HashMap<Box<str>, Vec<u32>> =
            HashMap::with_capacity(files.len().min(16_384));

        let mut lower_buf = Vec::with_capacity(128);
        let mut trigrams_buf = Vec::with_capacity(128);
        let mut token_buf = String::with_capacity(64);
        let mut tokens_buf = Vec::with_capacity(16);

        let mut step = 0usize;
        for (idx, symbol) in symbols.iter().enumerate() {
            check_cancel(step)?;
            step += 1;

            let rank = idx as u32;
            extract_trigrams(symbol, &mut lower_buf, &mut trigrams_buf);
            for &tri in &trigrams_buf {
                push_trigram_posting(&mut symbol_trigrams, tri, rank, MAX_SYMBOL_TRIGRAM_POSTINGS);
            }
            for_each_unique_token(symbol, &mut token_buf, &mut tokens_buf, |token| {
                push_token_posting(&mut symbol_tokens, token, rank, MAX_SYMBOL_TOKEN_POSTINGS);
            });
        }

        for (idx, file) in files.iter().enumerate() {
            check_cancel(step)?;
            step += 1;

            let rank = idx as u32;
            extract_trigrams(file, &mut lower_buf, &mut trigrams_buf);
            for &tri in &trigrams_buf {
                push_trigram_posting(&mut file_trigrams, tri, rank, MAX_FILE_TRIGRAM_POSTINGS);
            }
            for_each_unique_token(file, &mut token_buf, &mut tokens_buf, |token| {
                push_token_posting(&mut file_tokens, token, rank, MAX_FILE_TOKEN_POSTINGS);
            });
        }

        // Strip tombstoned ultra-common entries so they occupy no lookup slots.
        symbol_trigrams.retain(|_, list| !list.is_empty());
        symbol_tokens.retain(|_, list| !list.is_empty());
        file_trigrams.retain(|_, list| !list.is_empty());
        file_tokens.retain(|_, list| !list.is_empty());

        Ok(Self {
            symbol_trigrams,
            symbol_tokens,
            file_trigrams,
            file_tokens,
        })
    }

    /// Accumulate symbol-rank overlap scores for `query` (including both the
    /// full query and its bare symbol tail) into `scores`.
    pub(crate) fn accumulate_symbol_overlaps(&self, query: &str, scores: &mut HashMap<u32, u32>) {
        let bare = bare_symbol(query);
        let mut lower_buf = Vec::with_capacity(query.len());
        let mut trigrams = Vec::with_capacity(query.len());
        extract_trigrams(query, &mut lower_buf, &mut trigrams);
        if bare != query {
            let mut bare_trigrams = Vec::with_capacity(bare.len());
            extract_trigrams(bare, &mut lower_buf, &mut bare_trigrams);
            trigrams.extend_from_slice(&bare_trigrams);
            trigrams.sort_unstable();
            trigrams.dedup();
        }

        let mut token_buf = String::with_capacity(32);
        let mut tokens = Vec::with_capacity(8);
        for_each_unique_token(query, &mut token_buf, &mut tokens, |_| {});
        if bare != query {
            let mut bare_tokens = Vec::with_capacity(8);
            for_each_unique_token(bare, &mut token_buf, &mut bare_tokens, |_| {});
            tokens.extend(bare_tokens);
            tokens.sort_unstable();
            tokens.dedup();
        }

        accumulate_overlaps(
            &self.symbol_trigrams,
            &self.symbol_tokens,
            &trigrams,
            &tokens,
            scores,
        );
    }

    /// Return up to `limit` file ranks with the highest overlap against
    /// `file_query`, paired with their overlap score.
    pub(crate) fn candidate_file_ranks(&self, file_query: &str, limit: usize) -> Vec<(u32, u32)> {
        if file_query.is_empty() || limit == 0 {
            return Vec::new();
        }
        let mut lower_buf = Vec::with_capacity(file_query.len());
        let mut trigrams = Vec::with_capacity(file_query.len());
        extract_trigrams(file_query, &mut lower_buf, &mut trigrams);

        let mut token_buf = String::with_capacity(32);
        let mut tokens = Vec::with_capacity(8);
        for_each_unique_token(file_query, &mut token_buf, &mut tokens, |_| {});

        let mut scores: HashMap<u32, u32> = HashMap::new();
        accumulate_overlaps(
            &self.file_trigrams,
            &self.file_tokens,
            &trigrams,
            &tokens,
            &mut scores,
        );
        top_ranked_pairs(scores, limit)
    }

    /// Number of retained symbol trigrams (for diagnostics and tests).
    pub fn symbol_trigram_count(&self) -> usize {
        self.symbol_trigrams.len()
    }

    /// Number of retained symbol tokens (for diagnostics and tests).
    pub fn symbol_token_count(&self) -> usize {
        self.symbol_tokens.len()
    }

    /// Number of retained file trigrams (for diagnostics and tests).
    pub fn file_trigram_count(&self) -> usize {
        self.file_trigrams.len()
    }

    /// Number of retained file tokens (for diagnostics and tests).
    pub fn file_token_count(&self) -> usize {
        self.file_tokens.len()
    }
}

/// Intersect trigram and token posting lists into `scores`, prioritizing the
/// rarest posting lists first when the query produces more keys than the cap.
fn accumulate_overlaps(
    trigram_map: &HashMap<u32, Vec<u32>>,
    token_map: &HashMap<Box<str>, Vec<u32>>,
    trigrams: &[u32],
    tokens: &[String],
    scores: &mut HashMap<u32, u32>,
) {
    let mut tri_lists: Vec<&[u32]> = trigrams
        .iter()
        .filter_map(|tri| trigram_map.get(tri).map(Vec::as_slice))
        .collect();
    if tri_lists.len() > MAX_QUERY_TRIGRAMS {
        tri_lists.sort_unstable_by_key(|list| list.len());
        tri_lists.truncate(MAX_QUERY_TRIGRAMS);
    }
    for list in tri_lists {
        for &rank in list {
            *scores.entry(rank).or_insert(0) += TRIGRAM_WEIGHT;
        }
    }

    let mut tok_lists: Vec<&[u32]> = tokens
        .iter()
        .filter_map(|tok| token_map.get(tok.as_str()).map(Vec::as_slice))
        .collect();
    if tok_lists.len() > MAX_QUERY_TOKENS {
        tok_lists.sort_unstable_by_key(|list| list.len());
        tok_lists.truncate(MAX_QUERY_TOKENS);
    }
    for list in tok_lists {
        for &rank in list {
            *scores.entry(rank).or_insert(0) += TOKEN_WEIGHT;
        }
    }
}

/// Select up to `limit` `(rank, score)` entries ordered by `(score DESC, rank ASC)`.
pub(crate) fn top_ranked_pairs(scores: HashMap<u32, u32>, limit: usize) -> Vec<(u32, u32)> {
    if scores.is_empty() || limit == 0 {
        return Vec::new();
    }
    let mut entries: Vec<(u32, u32)> = scores.into_iter().collect();
    let cmp = |a: &(u32, u32), b: &(u32, u32)| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0));
    if entries.len() > limit {
        entries.select_nth_unstable_by(limit, cmp);
        entries.truncate(limit);
    }
    entries.sort_unstable_by(cmp);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arcs(items: &[&str]) -> Vec<Arc<str>> {
        items.iter().map(|s| Arc::from(*s)).collect()
    }

    #[test]
    fn builds_and_finds_typo_and_camel_case_candidates() {
        let symbols = arcs(&[
            "validate_token",
            "validate_session",
            "AuthService::handleRequest",
            "charge_card",
            "id",
        ]);
        let files = arcs(&["src/auth/handler.rs", "src/billing/charge.rs"]);
        let index =
            SymbolFuzzyIndex::build(&symbols, &files, &mut |_| Ok::<(), ()>(())).expect("build");

        let mut scores = HashMap::new();
        index.accumulate_symbol_overlaps("validate_tokn", &mut scores);
        let top = top_ranked_pairs(scores, 5);
        assert_eq!(top[0].0, 0, "validate_token should rank first: {top:?}");

        let mut camel_scores = HashMap::new();
        index.accumulate_symbol_overlaps("handleRquest", &mut camel_scores);
        let camel_top = top_ranked_pairs(camel_scores, 5);
        assert_eq!(
            camel_top[0].0, 2,
            "AuthService::handleRequest should rank first: {camel_top:?}"
        );

        // Short 2-char token without trigrams still matches via token index.
        let mut short_scores = HashMap::new();
        index.accumulate_symbol_overlaps("id", &mut short_scores);
        let short_top = top_ranked_pairs(short_scores, 5);
        assert_eq!(short_top[0].0, 4, "short token 'id' should match");
    }

    #[test]
    fn drops_ultra_common_trigrams_to_bound_memory() {
        // Create more than MAX_SYMBOL_TRIGRAM_POSTINGS symbols sharing "src/"
        // plus one distinctive symbol.
        let mut raw: Vec<String> = (0..=MAX_SYMBOL_TRIGRAM_POSTINGS + 10)
            .map(|i| format!("src/mod_{i}_item"))
            .collect();
        raw.push("src/unique_zebra_handler".to_string());
        let symbols: Vec<Arc<str>> = raw.iter().map(|s| Arc::from(s.as_str())).collect();

        let index =
            SymbolFuzzyIndex::build(&symbols, &[], &mut |_| Ok::<(), ()>(())).expect("build");
        let src_tri = pack_trigram(b's', b'r', b'c');
        assert!(
            !index.symbol_trigrams.contains_key(&src_tri),
            "ultra-common trigram 'src' should be dropped"
        );

        let mut scores = HashMap::new();
        index.accumulate_symbol_overlaps("unique_zebra_handlr", &mut scores);
        let top = top_ranked_pairs(scores, 5);
        assert_eq!(
            top[0].0 as usize,
            symbols.len() - 1,
            "selective trigrams still recall unique symbol"
        );
    }

    #[test]
    fn respects_cancellation_during_build() {
        let symbols: Vec<Arc<str>> = (0..1000)
            .map(|i| Arc::from(format!("symbol_name_{i}")))
            .collect();
        let mut checks = 0usize;
        let result = SymbolFuzzyIndex::build(&symbols, &[], &mut |step| {
            checks += 1;
            if step == 10 {
                Err("cancelled")
            } else {
                Ok(())
            }
        });
        assert_eq!(result.unwrap_err(), "cancelled");
        assert_eq!(checks, 11);
    }
}
