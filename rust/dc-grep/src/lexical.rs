//! The ranked lexical tier: *which files are about this*, rather than *which
//! lines contain this*.
//!
//! The exact matcher answers a question with a yes or a no. This one answers
//! a question that has no yes: a reader asking about "json response parsing"
//! is not asking for a substring, and every file in the repository is a worse
//! or better answer rather than a match or a miss. So this returns files in
//! rank order, and the caller decides how far down to read.
//!
//! ## What it is built on
//!
//! One inverted index, written in the same pass and the same published slot as
//! the trigram index ([`crate::index`]), read under the same shared lock and
//! the same integrity stamps. The weights on disk are the document side of a
//! score; the query side is applied here. That split is the whole reason this
//! module can serve two very different rankers without a branch in the reader:
//!
//!   - **`code-v1`** — this crate's tokeniser, BM25 weights, no model, no
//!     download, nothing to configure. It is what a build produces today.
//!   - **`wordpiece-30522`** — the term space every
//!     `opensearch-neural-sparse-encoding-doc-*` model and SPLADE emit. The
//!     document weights come from running that encoder offline; the query side
//!     is the model's own token weights. Nothing in this module needs to
//!     change to read one, which is the point of storing the vocabulary in
//!     the file rather than assuming it.
//!
//! A reader that finds a vocabulary it cannot supply query weights for refuses
//! the index by name. Scoring model weights with BM25's query side would
//! produce a plausible ranking that means nothing, and no field of the answer
//! would say so.
//!
//! ## What it is not
//!
//! It is not a replacement for the exact matcher and it is not a summariser.
//! It proposes files. Anything that needs lines still reads them, which is
//! also why a hash collision in the term space is survivable here: the worst a
//! collision does is propose a file that turns out not to matter.

pub(crate) mod ingest;
pub(crate) mod store;
pub(crate) mod token;
pub(crate) mod wordpiece;

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::index::{OpenFault, Published};
use crate::{DEFAULT_MAX_FILE_BYTES, build_walker, open_for_search, resolve_roots, slashed};
use store::{Reader, Vocabulary};

/// The term spaces a ranked index in this build may be published in.
///
/// A capability of the binary, not a property of any repository: `health` has
/// no root to ask. What one repository's index actually speaks is on every
/// `rank` response, which is where a caller should read it.
pub fn ranked_vocabularies() -> Vec<&'static str> {
    Vocabulary::ALL.iter().map(|v| v.as_str()).collect()
}

/// Where a ranked index's weights can come from, in the same order.
///
/// `code-v1` computes BM25 here from the repository's own text. A model
/// vocabulary carries weights a learned sparse encoder produced offline; no
/// model runs in this process for either.
pub fn ranked_engines() -> Vec<&'static str> {
    Vocabulary::ALL
        .iter()
        .map(|vocabulary| match vocabulary {
            Vocabulary::CodeV1 => "bm25",
            Vocabulary::WordPiece30522 => "learned-sparse",
        })
        .collect()
}

/// The first `max_tokens` WordPiece ids of `text` against `vocab` (token to
/// id), by the same tokeniser a `wordpiece-30522` query is split with.
///
/// Public so the document side can use it: `dc-sparse-encode` tokenises every
/// document through this function, which makes the documents and the queries
/// one implementation rather than two that the build-time parity gate has to
/// reconcile. Agreement with the model's own tokeniser is held by the
/// conformance fixture `the_tokeniser_reproduces_the_model_s_own` checks,
/// including the 98 codepoints of `TABLE_SKEW` where this build's newer
/// Unicode tables deliberately differ.
pub fn wordpiece_ids(text: &str, vocab: &HashMap<String, u32>, max_tokens: usize) -> Vec<u32> {
    wordpiece::token_ids_up_to(text, vocab, max_tokens)
}

/// Ranked files returned when the caller does not say.
///
/// Smaller than the exact searcher's fifty because a ranked list is read from
/// the top: past twenty the scores are usually indistinguishable and the rows
/// are context spent on files nobody will open.
pub const DEFAULT_MAX_RANKED: usize = 20;

/// The ceiling on `max_results`, whatever the caller asks for.
pub const MAX_MAX_RANKED: usize = 1_000;

/// Longest query accepted, in bytes.
///
/// A ranked query is a phrase, not a program. The exact searcher's four
/// kilobytes exist because a regex can legitimately be long; nothing here can.
pub const MAX_QUERY_BYTES: usize = 1_024;

/// Distinct terms taken from one query.
///
/// Every term walks a posting list, so an unbounded query is an unbounded
/// number of list walks. Terms past this are reported, never dropped quietly.
pub const MAX_QUERY_TERMS: usize = 64;

/// Error string returned when [`ranked_search_cancellable`] stops early because
/// its cooperative cancellation flag was tripped.
pub const SEARCH_CANCELLED_ERROR: &str = "ranked search cancelled";

/// Default maximum files live-scored during fallback when an index is missing,
/// partial, or has stale/new files.
pub const DEFAULT_FALLBACK_MAX_FILES: usize = 5_000;

/// Hard ceiling on `fallback_max_files`.
pub const HARD_FALLBACK_MAX_FILES: usize = 100_000;

/// Default maximum wall-clock duration for live fallback scoring, in milliseconds.
pub const DEFAULT_FALLBACK_MAX_DURATION_MS: u64 = 2_000;

/// Hard ceiling on `fallback_max_duration_ms`.
pub const HARD_FALLBACK_MAX_DURATION_MS: u64 = 30_000;

/// One ranked search.
#[derive(Debug, Deserialize)]
#[cfg_attr(any(test, feature = "schema"), derive(schemars::JsonSchema))]
pub struct RankedRequest {
    /// The words to rank by. Not a regular expression: it is tokenised by the
    /// same tokeniser that built the index, because a query split differently
    /// from the documents does not find fewer files, it finds wrong ones.
    pub query: String,
    /// The repository root. Every path is relative to it.
    pub root: PathBuf,
    /// Where under `root` to rank. Empty or "." means the whole repository.
    #[serde(default)]
    pub path: String,
    /// How many files to return before reporting truncation.
    #[serde(default)]
    pub max_results: usize,
    /// Optional cap on files live-scored during fallback. Zero uses the default (5,000).
    #[serde(default)]
    pub fallback_max_files: usize,
    /// Optional time budget in milliseconds for live fallback scoring. Zero uses the default (2,000ms).
    #[serde(default)]
    pub fallback_max_duration_ms: u64,
}

/// One ranked file.
#[derive(Debug, Serialize)]
#[cfg_attr(any(test, feature = "schema"), derive(schemars::JsonSchema))]
pub struct RankedHit {
    pub path: String,
    /// Higher is a better answer. Scores are comparable within one response
    /// and meaningless across two: they depend on the corpus, so a hit at 8.1
    /// here and one at 8.1 from another repository say nothing about each
    /// other. Deliberately not normalised to 0..1, which would imply exactly
    /// the comparison that does not hold.
    pub score: f32,
    /// How many of the query's terms this file holds at all.
    pub terms_present: usize,
    /// The indexed copy of this file is no longer what is on disk. The file
    /// is still returned — it was about the query when it was read — but a
    /// caller quoting it without reading it first would be quoting history.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stale: bool,
    /// `true` when this stale indexed file was rescored live from current disk
    /// bytes during this query (in-process metadata; omitted from wire schema).
    #[serde(skip)]
    pub live_rescored: bool,
}

/// The answer to one `RankedRequest`.
#[derive(Debug, Serialize)]
#[cfg_attr(any(test, feature = "schema"), derive(schemars::JsonSchema))]
pub struct RankedResponse {
    pub ok: bool,
    pub schema_version: u32,
    pub query: String,
    pub count: usize,
    pub files: Vec<RankedHit>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// The term space the index speaks, echoed so a caller can tell a BM25
    /// ranking from a learned one without asking a second question.
    pub vocabulary: String,
    /// Documents the ranking drew on.
    pub files_indexed: usize,
    /// Files the build that wrote this index reached, whether or not it could
    /// index them. With `files_indexed` this is how much of the repository the
    /// ranking covers, but read `complete` first: some files are never
    /// rankable by kind (binary, non-UTF-8) and are not a shortfall.
    pub files_seen: usize,
    /// Every file of text this engine admits is in this ranking: no ceiling
    /// stopped the build that wrote the index, the walk read everything it was
    /// shown (`walk_errors` is zero), and no admissible file was left out
    /// (`lexical_unindexed` is zero). `false` means the ranking is over part of
    /// the repository, and a file missing from it may be missing because it was
    /// never ranked, not because nothing in it is about the query.
    ///
    /// "Text this engine admits" is the walk's own admission rule: a file with a
    /// NUL byte or that is not valid UTF-8 is not rankable and does not count
    /// against this. (A UTF-8 byte-order mark is also refused by that rule today
    /// and is not counted either; that is a known gap in the rule, not a claim.)
    ///
    /// Always serialised, never omitted: a caller that cannot find this field
    /// is talking to a build that predates it, and must read that as "not
    /// known to be complete".
    pub complete: bool,
    /// The ceiling that ended the build, when one did. The same strings as
    /// `IndexResponse::lexical_limit_reason`: `lexical_postings` and
    /// `lexical_bytes` for this index's own, and `files`, `duration` or
    /// `input_bytes` for the walk's. Null with `complete: false` means the
    /// shortfall is `walk_errors` or `lexical_unindexed`, not a ceiling.
    pub lexical_limit_reason: Option<&'static str>,
    /// Directory entries the build's walk could not read. Whatever was under
    /// one is absent from this ranking and from every count above.
    pub walk_errors: usize,
    /// Files the build reached that are admissible text and are not in this
    /// ranking: unreadable, over the read bound and text by its first 8 KiB, changed while being read, over
    /// the per-document term cap, or missing from an imported encoding.
    pub lexical_unindexed: usize,
    /// Postings in the index. A size, not a verdict: whether the index covers
    /// the repository is `complete`.
    pub index_postings: usize,
    /// Query terms the index had never seen. Not an error — a word nothing
    /// contains simply scores nothing — but a query where this equals
    /// `terms_total` returned zero files for a reason worth printing.
    pub terms_unknown: usize,
    pub terms_total: usize,
    /// Query terms past `MAX_QUERY_TERMS`, which were not used.
    #[serde(skip_serializing_if = "crate::is_zero_usize")]
    pub terms_dropped: usize,
    /// Returned files whose indexed copy no longer matches the disk.
    pub stale_files: usize,
    /// Whether live fallback scoring ran to cover missing, partial, stale, or
    /// newly created files (only for `code-v1`, never `wordpiece-30522`).
    pub fallback_used: bool,
    /// Number of files scored live from disk during this query (including
    /// stale files rescored and newly created or unindexed files).
    pub fallback_files_scored: usize,
    /// Number of indexed files whose disk version changed and were rescored
    /// live from disk during this query.
    pub stale_files_rescored: usize,
    /// Set when live fallback stopped early because its file or time budget
    /// was reached.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub fallback_truncated: bool,
}

/// Runs one ranked search.
///
/// Every `Err` names a fault, and "there is no index" is one of them. It is
/// deliberately not an empty result: a repository that has never been indexed
/// and a repository where nothing is about the query are different facts, and
/// the whole reason this crate exists is that a caller told the second when it
/// means the first will act on it.
pub fn ranked_search(request: &RankedRequest) -> Result<RankedResponse, String> {
    ranked_search_inner(request, None)
}

/// Runs one ranked search with cooperative cancellation.
///
/// When `cancel` is set to `true`, live fallback walks and scoring stop
/// promptly and return `Err(SEARCH_CANCELLED_ERROR.to_string())`.
pub fn ranked_search_cancellable(
    request: &RankedRequest,
    cancel: &AtomicBool,
) -> Result<RankedResponse, String> {
    ranked_search_inner(request, Some(cancel))
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

fn ranked_search_inner(
    request: &RankedRequest,
    cancel: Option<&AtomicBool>,
) -> Result<RankedResponse, String> {
    if is_cancelled(cancel) {
        return Err(SEARCH_CANCELLED_ERROR.to_string());
    }
    if request.query.trim().is_empty() {
        return Err("query is required".to_string());
    }
    if request.query.len() > MAX_QUERY_BYTES {
        return Err(format!(
            "query is {} bytes, over the {MAX_QUERY_BYTES}-byte limit — \
             this is not a negative result, no search ran",
            request.query.len()
        ));
    }
    let (root, target) = resolve_roots(&request.root, &request.path)?;
    let scope = target
        .strip_prefix(&root)
        .ok()
        .and_then(|p| crate::slashed(p, false))
        .unwrap_or_default();

    let limit = match request.max_results {
        0 => DEFAULT_MAX_RANKED,
        n => n.min(MAX_MAX_RANKED),
    };
    let fallback_max_files = match request.fallback_max_files {
        0 => DEFAULT_FALLBACK_MAX_FILES,
        n => n.min(HARD_FALLBACK_MAX_FILES),
    };
    let fallback_max_duration = Duration::from_millis(match request.fallback_max_duration_ms {
        0 => DEFAULT_FALLBACK_MAX_DURATION_MS,
        ms => ms.min(HARD_FALLBACK_MAX_DURATION_MS),
    });

    // A missing index falls back to bounded live `code-v1` scoring; a busy or
    // corrupted/tampered/incompatible index is refused with its specific remedy.
    let published = match Published::open(&root) {
        Ok(published) => published,
        Err(OpenFault::Missing(_)) => {
            return ranked_search_live_only(
                &root,
                &scope,
                request,
                limit,
                fallback_max_files,
                fallback_max_duration,
                cancel,
            );
        }
        Err(OpenFault::Busy(message)) => return Err(message),
        Err(OpenFault::Unusable(message)) => return Err(unusable_index(&message)),
    };
    let bytes = crate::index::read_bounded(
        &published.slot.join("lexical.bin"),
        published.max_cache_file_bytes,
    )?;
    let reader = Reader::open(bytes)?;

    // The query side is a property of the vocabulary. Both paths end in the
    // same `(term_id, query_weight)` list, and everything after this point is
    // shared — which is the point of storing the vocabulary rather than
    // inferring it. Applying one vocabulary's query side to the other's
    // document weights would rank confidently and mean nothing.
    let (ordered, terms_total, terms_dropped) = match reader.vocabulary() {
        Vocabulary::CodeV1 => parse_code_v1_query(&request.query)?,
        Vocabulary::WordPiece30522 => parse_wordpiece_query(&request.query, &reader)?,
    };

    // Strict vocabulary isolation: never run live `code-v1` BM25 fallback
    // against a `wordpiece-30522` learned-sparse index.
    if reader.vocabulary() == Vocabulary::WordPiece30522 {
        let mut scores: HashMap<u32, (f32, usize)> = HashMap::new();
        let mut terms_unknown = 0usize;
        for (term, query_tf) in &ordered {
            let Some((postings, _df)) = reader.postings_for(*term) else {
                terms_unknown += 1;
                continue;
            };
            let query_side = reader.query_weight(*term);
            if query_side <= 0.0 {
                continue;
            }
            for posting in postings {
                let entry = scores.entry(posting.file_id).or_insert((0.0, 0));
                entry.0 += query_side * posting.weight * query_tf;
                entry.1 += 1;
            }
        }

        let mut ranked: Vec<(String, f32, usize)> = Vec::new();
        for (file_id, (score, present)) in scores {
            let Some(path) = reader.path(file_id) else {
                continue;
            };
            if !crate::contained_relative(path) {
                continue;
            }
            if !scope.is_empty() && !in_scope(path, &scope) {
                continue;
            }
            if score > 0.0 {
                ranked.push((path.to_string(), score, present));
            }
        }

        ranked.sort_unstable_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        let truncated = ranked.len() > limit;
        ranked.truncate(limit);

        let evidence = tgrep_core::meta::read_file_evidence(&published.slot)
            .map_err(|err| format!("ranked index evidence is unreadable: {err}"))?;
        let mut stale_files = 0usize;
        let mut files = Vec::with_capacity(ranked.len());
        for (path, score, terms_present) in ranked {
            let Some(stale) = is_stale(&root, &path, &evidence) else {
                continue;
            };
            if stale {
                stale_files += 1;
            }
            files.push(RankedHit {
                path,
                score,
                terms_present,
                stale,
                live_rescored: false,
            });
        }

        return Ok(RankedResponse {
            ok: true,
            schema_version: crate::SCHEMA_VERSION,
            query: request.query.clone(),
            count: files.len(),
            files,
            truncated,
            limit: truncated.then_some(limit),
            vocabulary: reader.vocabulary().to_string(),
            files_indexed: reader.files(),
            files_seen: reader.files_seen(),
            complete: reader.complete(),
            walk_errors: reader.walk_errors(),
            lexical_unindexed: reader.unindexed(),
            lexical_limit_reason: reader.stopped_by().map(store::Limit::as_str),
            index_postings: reader.postings_len(),
            terms_unknown,
            terms_total,
            terms_dropped,
            stale_files,
            fallback_used: false,
            fallback_files_scored: 0,
            stale_files_rescored: 0,
            fallback_truncated: false,
        });
    }

    // `Vocabulary::CodeV1`: combine the published index with bounded live
    // scoring over stale, newly created, or unindexed files.
    let evidence = tgrep_core::meta::read_file_evidence(&published.slot)
        .map_err(|err| format!("ranked index evidence is unreadable: {err}"))?;
    let mut indexed_paths: HashMap<&str, u32> = HashMap::with_capacity(reader.files());
    for fid in 0..reader.files() {
        if let Some(p) = reader.path(fid as u32) {
            indexed_paths.insert(p, fid as u32);
        }
    }
    let query_term_set: HashSet<u32> = ordered.iter().map(|(term, _)| *term).collect();

    let started = Instant::now();
    let mut stale_file_ids: HashSet<u32> = HashSet::new();
    let mut live_docs: Vec<LiveDoc> = Vec::new();
    let mut fallback_files_scored = 0usize;
    let mut stale_files_rescored = 0usize;
    let mut new_files_count = 0usize;
    let mut fallback_truncated = false;

    if let Ok(builder) = build_walker(&root, &root, true, false) {
        for entry in builder.build() {
            if is_cancelled(cancel) {
                return Err(SEARCH_CANCELLED_ERROR.to_string());
            }
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let Some(path) = entry
                .path()
                .strip_prefix(&root)
                .ok()
                .and_then(|p| slashed(p, false))
            else {
                continue;
            };
            if let Some(&fid) = indexed_paths.get(path.as_str()) {
                // Fast path: stat-only check for indexed files.
                let is_unchanged = entry
                    .metadata()
                    .ok()
                    .and_then(|meta| {
                        evidence
                            .version(&path)
                            .map(|recorded| *recorded == tgrep_core::meta::file_version(&meta))
                    })
                    .unwrap_or(false);
                if is_unchanged {
                    continue;
                }
                if fallback_files_scored >= fallback_max_files
                    || started.elapsed() >= fallback_max_duration
                {
                    fallback_truncated = true;
                    break;
                }
                stale_file_ids.insert(fid);
                fallback_files_scored += 1;
                stale_files_rescored += 1;
                if let Some((doc_len, query_tfs)) = read_and_tokenize_live(
                    entry.path(),
                    published.max_file_bytes,
                    published.max_terms_per_document,
                    &query_term_set,
                ) {
                    live_docs.push(LiveDoc {
                        path,
                        doc_len,
                        query_tfs,
                        stale: true,
                        live_rescored: true,
                    });
                }
            } else {
                if fallback_files_scored >= fallback_max_files
                    || started.elapsed() >= fallback_max_duration
                {
                    fallback_truncated = true;
                    break;
                }
                if let Some((doc_len, query_tfs)) = read_and_tokenize_live(
                    entry.path(),
                    published.max_file_bytes,
                    published.max_terms_per_document,
                    &query_term_set,
                ) {
                    fallback_files_scored += 1;
                    new_files_count += 1;
                    live_docs.push(LiveDoc {
                        path,
                        doc_len,
                        query_tfs,
                        stale: false,
                        live_rescored: false,
                    });
                }
            }
        }
    }

    let fallback_used = fallback_files_scored > 0 || fallback_truncated;
    let corpus_files = reader.files() + new_files_count;
    let avg_doc_len = if reader.files() > 0 && reader.avg_doc_len() > 0.0 {
        reader.avg_doc_len()
    } else if !live_docs.is_empty() {
        let total: u64 = live_docs.iter().map(|d| u64::from(d.doc_len)).sum();
        (total as f64 / live_docs.len() as f64) as f32
    } else {
        1.0
    };

    // Summed in sorted `term_id` order (`ordered`) so floating-point scores
    // are deterministic across repeated runs.
    let mut indexed_scores: HashMap<u32, (f32, usize)> = HashMap::new();
    let mut live_scores: Vec<(f32, usize)> = vec![(0.0, 0); live_docs.len()];
    let mut terms_unknown = 0usize;
    for (term, query_tf) in &ordered {
        let indexed_postings = reader.postings_for(*term);
        let mut df: usize = indexed_postings.as_ref().map_or(0, |(_, df)| *df as usize);
        if let Some((postings, _)) = &indexed_postings
            && !stale_file_ids.is_empty()
        {
            for posting in postings {
                if stale_file_ids.contains(&posting.file_id) {
                    df = df.saturating_sub(1);
                }
            }
        }
        for doc in &live_docs {
            if doc.tf_for(*term) > 0.0 {
                df += 1;
            }
        }
        if df == 0 {
            terms_unknown += 1;
            continue;
        }
        let query_side = store::bm25_idf(df as u32, corpus_files.max(1));
        if query_side <= 0.0 {
            continue;
        }
        if let Some((postings, _)) = indexed_postings {
            for posting in postings {
                if stale_file_ids.contains(&posting.file_id) {
                    continue;
                }
                let entry = indexed_scores.entry(posting.file_id).or_insert((0.0, 0));
                entry.0 += query_side * posting.weight * query_tf;
                entry.1 += 1;
            }
        }
        for (idx, doc) in live_docs.iter().enumerate() {
            let tf = doc.tf_for(*term);
            if tf > 0.0 {
                let weight = store::bm25_doc_weight(tf, doc.doc_len, avg_doc_len);
                live_scores[idx].0 += query_side * weight * query_tf;
                live_scores[idx].1 += 1;
            }
        }
    }

    // Scope, then rank. `known_stale` is `Some((stale, live_rescored))`
    // for live-scored hits and `None` for indexed hits (whose staleness is
    // checked via `is_stale`).
    struct RankedCandidate {
        path: String,
        score: f32,
        terms_present: usize,
        known_stale: Option<(bool, bool)>,
    }
    let mut ranked: Vec<RankedCandidate> = Vec::new();
    for (file_id, (score, present)) in indexed_scores {
        let Some(path) = reader.path(file_id) else {
            continue;
        };
        if !crate::contained_relative(path) {
            continue;
        }
        if !scope.is_empty() && !in_scope(path, &scope) {
            continue;
        }
        if score > 0.0 {
            ranked.push(RankedCandidate {
                path: path.to_string(),
                score,
                terms_present: present,
                known_stale: None,
            });
        }
    }
    for (doc, (score, present)) in live_docs.into_iter().zip(live_scores) {
        if !crate::contained_relative(&doc.path) {
            continue;
        }
        if !scope.is_empty() && !in_scope(&doc.path, &scope) {
            continue;
        }
        if score > 0.0 {
            ranked.push(RankedCandidate {
                path: doc.path,
                score,
                terms_present: present,
                known_stale: Some((doc.stale, doc.live_rescored)),
            });
        }
    }

    // Descending by score, then ascending by path.
    ranked.sort_unstable_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.path.cmp(&b.path))
    });
    let truncated = ranked.len() > limit;
    ranked.truncate(limit);

    let mut stale_files = 0usize;
    let mut files = Vec::with_capacity(ranked.len());
    for candidate in ranked {
        let RankedCandidate {
            path,
            score,
            terms_present,
            known_stale,
        } = candidate;
        let (stale, live_rescored) = match known_stale {
            Some((stale, live_rescored)) => (stale, live_rescored),
            None => match is_stale(&root, &path, &evidence) {
                Some(stale) => (stale, false),
                None => continue,
            },
        };
        if stale {
            stale_files += 1;
        }
        files.push(RankedHit {
            path,
            score,
            terms_present,
            stale,
            live_rescored,
        });
    }

    Ok(RankedResponse {
        ok: true,
        schema_version: crate::SCHEMA_VERSION,
        query: request.query.clone(),
        count: files.len(),
        files,
        truncated,
        limit: truncated.then_some(limit),
        vocabulary: reader.vocabulary().to_string(),
        files_indexed: reader.files(),
        files_seen: reader.files_seen(),
        complete: reader.complete(),
        walk_errors: reader.walk_errors(),
        lexical_unindexed: reader.unindexed(),
        lexical_limit_reason: reader.stopped_by().map(store::Limit::as_str),
        index_postings: reader.postings_len(),
        terms_unknown,
        terms_total,
        terms_dropped,
        stale_files,
        fallback_used,
        fallback_files_scored,
        stale_files_rescored,
        fallback_truncated,
    })
}

struct LiveDoc {
    path: String,
    doc_len: u32,
    /// Sorted by `term_id` for fast lookup.
    query_tfs: Vec<(u32, f32)>,
    stale: bool,
    live_rescored: bool,
}

impl LiveDoc {
    fn tf_for(&self, term: u32) -> f32 {
        self.query_tfs
            .binary_search_by_key(&term, |(id, _)| *id)
            .map_or(0.0, |idx| self.query_tfs[idx].1)
    }
}

type ParsedQuery = (Vec<(u32, f32)>, usize, usize);

fn parse_code_v1_query(query: &str) -> Result<ParsedQuery, String> {
    let mut query_terms: HashMap<u32, f32> = HashMap::new();
    let mut terms_total = 0usize;
    let mut terms_dropped = 0usize;
    token::terms_of(query, |term| {
        terms_total += 1;
        let id = token::term_id(term);
        if query_terms.len() >= MAX_QUERY_TERMS && !query_terms.contains_key(&id) {
            terms_dropped += 1;
            return;
        }
        *query_terms.entry(id).or_insert(0.0) += 1.0;
    });
    if query_terms.is_empty() {
        return Err(format!(
            "query {query:?} produced no indexable terms — every word was shorter than \
             {} characters or longer than {} bytes, so no ranking was produced",
            token::MIN_TERM_CHARS,
            token::MAX_TERM_BYTES
        ));
    }
    let mut ordered: Vec<(u32, f32)> = query_terms.into_iter().collect();
    ordered.sort_unstable_by_key(|(term, _)| *term);
    Ok((ordered, terms_total, terms_dropped))
}

fn parse_wordpiece_query(query: &str, reader: &Reader) -> Result<ParsedQuery, String> {
    let mut query_terms: HashMap<u32, f32> = HashMap::new();
    let mut terms_total = 0usize;
    let mut terms_dropped = 0usize;
    for id in wordpiece::token_ids(query, reader) {
        terms_total += 1;
        if query_terms.len() >= MAX_QUERY_TERMS && !query_terms.contains_key(&id) {
            terms_dropped += 1;
            continue;
        }
        *query_terms.entry(id).or_insert(0.0) += 1.0;
    }
    if query_terms.is_empty() {
        return Err(format!(
            "query {query:?} produced no tokens in this index's vocabulary, so no \
             ranking was produced"
        ));
    }
    let mut ordered: Vec<(u32, f32)> = query_terms.into_iter().collect();
    ordered.sort_unstable_by_key(|(term, _)| *term);
    Ok((ordered, terms_total, terms_dropped))
}

/// Reads and tokenises one file live for `code-v1` fallback scoring, applying
/// the exact same size, text-admission, and term-cap rules as `build_index`.
fn read_and_tokenize_live(
    path: &Path,
    max_file_bytes: u64,
    max_terms_per_document: usize,
    query_terms: &HashSet<u32>,
) -> Option<(u32, Vec<(u32, f32)>)> {
    let file = open_for_search(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() >= max_file_bytes {
        return None;
    }
    let mut bytes = Vec::new();
    (&file).take(max_file_bytes).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 >= max_file_bytes || !crate::index::is_admitted_text(&bytes, false) {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut doc_len: u32 = 0;
    let mut tfs: HashMap<u32, f32> = HashMap::new();
    let whole = token::terms_of_with_cap(text, max_terms_per_document, |term| {
        doc_len = doc_len.saturating_add(1);
        let id = token::term_id(term);
        if query_terms.contains(&id) {
            *tfs.entry(id).or_insert(0.0) += 1.0;
        }
    });
    if !whole {
        return None;
    }
    let mut query_tfs: Vec<(u32, f32)> = tfs.into_iter().collect();
    query_tfs.sort_unstable_by_key(|(id, _)| *id);
    Some((doc_len, query_tfs))
}

/// Bounded live `code-v1` fallback when no published index exists yet.
fn ranked_search_live_only(
    root: &Path,
    scope: &str,
    request: &RankedRequest,
    limit: usize,
    fallback_max_files: usize,
    fallback_max_duration: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<RankedResponse, String> {
    if is_cancelled(cancel) {
        return Err(SEARCH_CANCELLED_ERROR.to_string());
    }
    let (ordered, terms_total, terms_dropped) = parse_code_v1_query(&request.query)?;
    let query_term_set: HashSet<u32> = ordered.iter().map(|(term, _)| *term).collect();

    let started = Instant::now();
    let mut live_docs: Vec<LiveDoc> = Vec::new();
    let mut files_seen = 0usize;
    let mut walk_errors = 0usize;
    let mut fallback_files_scored = 0usize;
    let mut fallback_truncated = false;

    for entry in build_walker(root, root, true, false)?.build() {
        if is_cancelled(cancel) {
            return Err(SEARCH_CANCELLED_ERROR.to_string());
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                walk_errors += 1;
                continue;
            }
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        files_seen += 1;
        if fallback_files_scored >= fallback_max_files || started.elapsed() >= fallback_max_duration
        {
            fallback_truncated = true;
            break;
        }
        let Some(path) = entry
            .path()
            .strip_prefix(root)
            .ok()
            .and_then(|p| slashed(p, false))
        else {
            continue;
        };
        if let Some((doc_len, query_tfs)) = read_and_tokenize_live(
            entry.path(),
            DEFAULT_MAX_FILE_BYTES,
            token::MAX_TERMS_PER_DOCUMENT,
            &query_term_set,
        ) {
            fallback_files_scored += 1;
            live_docs.push(LiveDoc {
                path,
                doc_len,
                query_tfs,
                stale: false,
                live_rescored: false,
            });
        }
    }

    let corpus_files = live_docs.len();
    let avg_doc_len = if corpus_files > 0 {
        let total: u64 = live_docs.iter().map(|d| u64::from(d.doc_len)).sum();
        (total as f64 / corpus_files as f64) as f32
    } else {
        1.0
    };

    let mut live_scores: Vec<(f32, usize)> = vec![(0.0, 0); live_docs.len()];
    let mut terms_unknown = 0usize;
    for (term, query_tf) in &ordered {
        let df = live_docs
            .iter()
            .filter(|doc| doc.tf_for(*term) > 0.0)
            .count();
        if df == 0 {
            terms_unknown += 1;
            continue;
        }
        let query_side = store::bm25_idf(df as u32, corpus_files.max(1));
        if query_side <= 0.0 {
            continue;
        }
        for (idx, doc) in live_docs.iter().enumerate() {
            let tf = doc.tf_for(*term);
            if tf > 0.0 {
                let weight = store::bm25_doc_weight(tf, doc.doc_len, avg_doc_len);
                live_scores[idx].0 += query_side * weight * query_tf;
                live_scores[idx].1 += 1;
            }
        }
    }

    let mut ranked: Vec<(String, f32, usize)> = Vec::new();
    for (doc, (score, present)) in live_docs.into_iter().zip(live_scores) {
        if !crate::contained_relative(&doc.path) {
            continue;
        }
        if !scope.is_empty() && !in_scope(&doc.path, scope) {
            continue;
        }
        if score > 0.0 {
            ranked.push((doc.path, score, present));
        }
    }

    ranked.sort_unstable_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    let truncated = ranked.len() > limit;
    ranked.truncate(limit);

    let files: Vec<RankedHit> = ranked
        .into_iter()
        .map(|(path, score, terms_present)| RankedHit {
            path,
            score,
            terms_present,
            stale: false,
            live_rescored: false,
        })
        .collect();

    Ok(RankedResponse {
        ok: true,
        schema_version: crate::SCHEMA_VERSION,
        query: request.query.clone(),
        count: files.len(),
        files,
        truncated,
        limit: truncated.then_some(limit),
        vocabulary: Vocabulary::CodeV1.to_string(),
        files_indexed: 0,
        files_seen,
        complete: false,
        walk_errors,
        lexical_unindexed: 0,
        lexical_limit_reason: None,
        index_postings: 0,
        terms_unknown,
        terms_total,
        terms_dropped,
        stale_files: 0,
        fallback_used: true,
        fallback_files_scored,
        stale_files_rescored: 0,
        fallback_truncated,
    })
}

/// The refusal for an index that cannot be used: what is wrong, and the remedy.
///
/// The remedy is added only when the cause does not already give it. A slot
/// from an older schema is refused with "rebuild with dcgrep index", and
/// appending "build one with `dcgrep index`" to that told the reader the same
/// instruction twice in one sentence.
fn unusable_index(cause: &str) -> String {
    if cause.contains("dcgrep index") {
        format!("no ranked index for this repository ({cause})")
    } else {
        format!("no ranked index for this repository ({cause}); build one with `dcgrep index`")
    }
}

/// Whether `path` is inside `scope`, by path component and not by prefix.
///
/// A plain `starts_with` puts `src/lib_old.rs` inside a scope of `src/lib`,
/// which is a different directory and usually a different answer.
fn in_scope(path: &str, scope: &str) -> bool {
    path == scope
        || path
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether the file on disk still matches what the index read.
///
/// A file the index has no evidence for is not called stale: the index never
/// claimed to have read it, and reporting "changed" about something never seen
/// would be an assertion from an absence.
/// `None` when `path` is not inside `root`. The caller drops it.
/// `Some(true)` when the file is gone or no longer the indexed bytes.
fn is_stale(
    root: &std::path::Path,
    path: &str,
    evidence: &tgrep_core::meta::FileEvidence,
) -> Option<bool> {
    if !crate::contained_relative(path) {
        return None;
    }
    let Some(recorded) = evidence.version(path) else {
        return Some(false);
    };
    let file = match crate::open_inside_root(root, path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => return None,
        // Gone, or no longer openable. It is not what the index read.
        Err(_) => return Some(true),
    };
    match file.metadata() {
        Ok(metadata) => Some(*recorded != tgrep_core::meta::file_version(&metadata)),
        Err(_) => Some(true),
    }
}
