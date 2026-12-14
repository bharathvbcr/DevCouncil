//! Range-level breaking-change check over a single `devmap-store` session.
//!
//! Evaluates every changed eligible source file in `<since>..<head>` inside one
//! store session (avoiding per-file process startup and any 16-file fan-out cap),
//! classifying `Removed`, `SignatureChanged`, and `Changed` symbols that have
//! confident callers (`broken_callers`), plus API route `shape_mismatches` and
//! `missing_in_handler` fields.
//!
//! Fails closed on degraded states: any changed eligible source file exceeding
//! [`devmap_extract::MAX_SOURCE_BYTES`], failing to parse, unreadable, or
//! missing from the index records a structured [`DiffCheckDegraded`] diagnostic
//! and sets `complete = false`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use devmap_extract::languages::{liveness_unit_for_language, LivenessUnit};
#[cfg(feature = "parse")]
use devmap_extract::model::{ExtractedSymbol, ParseOutcome};
use devmap_extract::subprocess::{git, run_bounded, Bounds, Captured};
use devmap_store::Store;
use serde::{Deserialize, Serialize};

use crate::api_routes::{route_map, shape_check_over, text_may_consume_mapped_route, ScanBudget};
use crate::cancel::Cancel;
use crate::engine::{graph_core_for_store_cancellable, PREVIEW_CALLER_MIN_CONFIDENCE};
use crate::model::PreviewCaller;
#[cfg(feature = "parse")]
use crate::model::PreviewChange;

/// Kind of breaking change reported by [`diff_check_store`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffCheckFindingKind {
    BreakingSymbolRemoved,
    BreakingSignatureChanged,
    ApiShapeMismatch,
}

impl DiffCheckFindingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BreakingSymbolRemoved => "breaking_symbol_removed",
            Self::BreakingSignatureChanged => "breaking_signature_changed",
            Self::ApiShapeMismatch => "api_shape_mismatch",
        }
    }
}

/// One breaking-change finding in `<since>..<head>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffCheckFinding {
    pub kind: DiffCheckFindingKind,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualified_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verb: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub broken_callers: Vec<PreviewCaller>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_in_handler: Vec<String>,
}

/// Structured degraded diagnostic; non-empty means `complete == false` and callers
/// must fail closed rather than treating the pull request as clean.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffCheckDegraded {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub reason: String,
}

/// Options controlling [`diff_check_store`].
#[derive(Clone)]
pub struct DiffCheckOptions {
    /// Post-image commit/revision. When `None`, defaults to the store's indexed
    /// `head_sha` (or `HEAD` if unavailable).
    pub head: Option<String>,
    /// Minimum caller edge confidence for `broken_callers`.
    pub min_confidence: f32,
    /// File count cap for route consumer scanning. The head-blob reads that
    /// check a dirty checkout against the head spend what the scan left of
    /// this cap and of its byte cap.
    pub max_route_files: usize,
    /// Per-file byte cap for route consumer scanning.
    pub max_route_file_bytes: u64,
    /// Cooperative cancellation token checked before each file and during route scans.
    pub cancel: Cancel,
}

impl Default for DiffCheckOptions {
    fn default() -> Self {
        Self {
            head: None,
            min_confidence: PREVIEW_CALLER_MIN_CONFIDENCE,
            max_route_files: 5_000,
            max_route_file_bytes: 1 << 20,
            cancel: Cancel::new(),
        }
    }
}

/// Canonical JSON report for `devmap diff-check --since <base> --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffCheckReport {
    pub change: String,
    pub base_sha: String,
    pub head_sha: String,
    pub complete: bool,
    pub cancelled: bool,
    pub files_total: usize,
    pub files_checked: usize,
    pub files_skipped_non_source: usize,
    pub findings: Vec<DiffCheckFinding>,
    pub degraded: Vec<DiffCheckDegraded>,
}

/// Eligibility rule for diff-check source files (matches Waylode's
/// `preview_path_eligible`: indexable source, non-fixture, non-data).
pub fn is_diff_check_eligible(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    if norm.trim().is_empty() {
        return false;
    }
    if !devmap_extract::is_indexable_source(&norm) {
        return false;
    }
    if devmap_extract::wiring::is_fixture_path(&norm) {
        return false;
    }
    let lang = devmap_extract::detect_language(Path::new(&norm));
    !matches!(liveness_unit_for_language(lang), LivenessUnit::Data)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FileChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed { old_path: String },
}

#[derive(Debug, Clone)]
struct ChangedEntry {
    path: String,
    kind: FileChangeKind,
}

fn validate_rev(rev: &str, label: &str) -> Result<String> {
    let trimmed = rev.trim();
    if trimmed.is_empty() {
        anyhow::bail!("{label} revision cannot be empty");
    }
    if trimmed.starts_with('-') {
        anyhow::bail!("{label} revision {trimmed:?} must not start with '-'");
    }
    if trimmed.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
        anyhow::bail!("{label} revision contains control characters");
    }
    Ok(trimmed.to_string())
}

/// Bounds for every git read here. A diff-check runs inside the PR gate, so a
/// git that hangs or floods must fail the check rather than the gate: a
/// rev-parse or a name-status listing that does not answer in this time, or
/// answers with more than this many bytes, is an error rather than a partial
/// change set.
const GIT_BOUNDS: Bounds = Bounds {
    deadline: Duration::from_secs(60),
    stdout_cap: 32 * 1024 * 1024,
    stderr_cap: 64 * 1024,
};

/// Run git in `root` through the kernel's bounded runner (deadline, output
/// caps, no prompts), with `stdout_cap` as the stdout bound. A spawn failure
/// or a missed deadline is an `Err`; a non-zero exit and a capped stdout
/// (`stdout_truncated`) are returned for the caller to judge, because a blob
/// read cut one byte past its limit is how an over-budget blob is recognised.
/// Every caller refuses a truncated answer as incomplete.
fn run_git(root: &Path, args: &[&str], stdout_cap: usize) -> Result<Captured> {
    let mut command = git(root, args.iter().copied())
        .map_err(|e| anyhow::anyhow!("git {args:?} in {}: {e}", root.display()))?;
    run_bounded(
        &mut command,
        Bounds {
            stdout_cap,
            ..GIT_BOUNDS
        },
    )
    .map_err(|e| anyhow::anyhow!("git {args:?} in {}: {e}", root.display()))
}

fn git_rev_parse(root: &Path, rev: &str) -> Result<String> {
    let rev = validate_rev(rev, "git")?;
    let verify = format!("{rev}^{{commit}}");
    let out = run_git(
        root,
        &["rev-parse", "--verify", "--quiet", &verify],
        GIT_BOUNDS.stdout_cap,
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "git rev-parse {rev} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if out.stdout_truncated {
        anyhow::bail!(
            "git rev-parse {rev} produced more than {} bytes; the answer would be incomplete",
            GIT_BOUNDS.stdout_cap
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn git_changed_files(root: &Path, base_sha: &str, head_sha: &str) -> Result<Vec<ChangedEntry>> {
    let range = format!("{base_sha}..{head_sha}");
    let out = run_git(
        root,
        &[
            "diff",
            "--name-status",
            "--find-renames",
            "-z",
            &range,
            "--",
        ],
        GIT_BOUNDS.stdout_cap,
    )?;
    if !out.status.success() {
        anyhow::bail!(
            "git diff {range} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if out.stdout_truncated {
        anyhow::bail!(
            "git diff {range} produced more than {} bytes; the changed-file list would be \
             incomplete",
            GIT_BOUNDS.stdout_cap
        );
    }
    let tokens: Vec<&[u8]> = out
        .stdout
        .split(|&b| b == 0)
        .filter(|tok| !tok.is_empty())
        .collect();
    let mut entries = Vec::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        let status = String::from_utf8_lossy(tokens[idx]);
        idx += 1;
        let code = status.as_bytes().first().copied().unwrap_or(b'M');
        match code {
            b'R' | b'C' => {
                if idx + 1 >= tokens.len() {
                    break;
                }
                let old_path = String::from_utf8_lossy(tokens[idx]).into_owned();
                let new_path = String::from_utf8_lossy(tokens[idx + 1]).into_owned();
                idx += 2;
                let kind = if code == b'R' {
                    FileChangeKind::Renamed { old_path }
                } else {
                    FileChangeKind::Added
                };
                entries.push(ChangedEntry {
                    path: new_path,
                    kind,
                });
            }
            b'A' => {
                if idx >= tokens.len() {
                    break;
                }
                let path = String::from_utf8_lossy(tokens[idx]).into_owned();
                idx += 1;
                entries.push(ChangedEntry {
                    path,
                    kind: FileChangeKind::Added,
                });
            }
            b'D' => {
                if idx >= tokens.len() {
                    break;
                }
                let path = String::from_utf8_lossy(tokens[idx]).into_owned();
                idx += 1;
                entries.push(ChangedEntry {
                    path,
                    kind: FileChangeKind::Deleted,
                });
            }
            _ => {
                if idx >= tokens.len() {
                    break;
                }
                let path = String::from_utf8_lossy(tokens[idx]).into_owned();
                idx += 1;
                entries.push(ChangedEntry {
                    path,
                    kind: FileChangeKind::Modified,
                });
            }
        }
    }
    Ok(entries)
}

enum BlobRead {
    Content(String),
    TooLarge { bytes: u64 },
    Unreadable(String),
}

/// Decide from what `git cat-file -s` printed whether a blob may be read
/// under `limit`: `None` to go on and read it, or the result to return before
/// any of its content is read. Output that is not one decimal size (empty,
/// not a number, out of range, or cut off by the output cap) is
/// `Unreadable`: without a size the content read would not be bounded by
/// `limit`, so the blob is left unverified instead.
fn blob_size_refusal(stdout: &[u8], truncated: bool, limit: u64) -> Option<BlobRead> {
    let size = std::str::from_utf8(stdout)
        .ok()
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|text| text.parse::<u64>().ok());
    match size {
        Some(bytes) if !truncated => (bytes > limit).then_some(BlobRead::TooLarge { bytes }),
        _ => Some(BlobRead::Unreadable(
            "git did not report a size that could be read for the blob; it is unverified"
                .to_string(),
        )),
    }
}

/// Read the blob at `rev:rel_path`, reading no more than `limit` bytes of its
/// content (plus one, to tell a blob over the limit from one at it). A blob
/// whose size git reports as over `limit` is `TooLarge` with that size and
/// its content is not read; when git reports no usable size the blob is
/// `Unreadable` and its content is not read either.
fn git_read_blob(root: &Path, rev: &str, rel_path: &str, limit: u64) -> BlobRead {
    let spec = format!("{rev}:{rel_path}");
    let size_out = run_git(root, &["cat-file", "-s", &spec], GIT_BOUNDS.stdout_cap);
    match size_out {
        Ok(out) if out.status.success() => {
            if let Some(refusal) = blob_size_refusal(&out.stdout, out.stdout_truncated, limit) {
                return refusal;
            }
        }
        Ok(out) => {
            return BlobRead::Unreadable(String::from_utf8_lossy(&out.stderr).trim().to_string());
        }
        Err(err) => return BlobRead::Unreadable(err.to_string()),
    }

    // One byte past the limit is enough to know the blob is over it.
    let blob_cap = usize::try_from(limit)
        .unwrap_or(usize::MAX)
        .saturating_add(1);
    let out = run_git(root, &["cat-file", "-p", &spec], blob_cap);
    match out {
        Ok(out) if out.status.success() => {
            if out.stdout_truncated || out.stdout.len() as u64 > limit {
                return BlobRead::TooLarge {
                    bytes: out.stdout.len() as u64,
                };
            }
            match String::from_utf8(out.stdout) {
                Ok(text) => BlobRead::Content(text),
                Err(_) => BlobRead::Unreadable("blob is not valid UTF-8".to_string()),
            }
        }
        Ok(out) => BlobRead::Unreadable(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(err) => BlobRead::Unreadable(err.to_string()),
    }
}

/// Evaluate all changed eligible source files in `<since>..<head>` inside a single
/// [`Store`] session and report breaking symbol removals, signature changes with
/// confident callers, and API route shape mismatches.
pub fn diff_check_store(
    store: &Store,
    root: &Path,
    since: &str,
    options: &DiffCheckOptions,
) -> Result<DiffCheckReport> {
    let base_sha = git_rev_parse(root, since)?;
    let indexed_head = store.latest_generation_head_sha()?;
    let head_rev = match options.head.as_deref() {
        Some(h) => h.to_string(),
        None => indexed_head
            .clone()
            .filter(|s| !s.is_empty() && s != "unavailable")
            .unwrap_or_else(|| "HEAD".to_string()),
    };
    let head_sha = git_rev_parse(root, &head_rev)?;
    let change = format!("{base_sha}..{head_sha}");

    let mut degraded: Vec<DiffCheckDegraded> = Vec::new();
    let mut findings: Vec<DiffCheckFinding> = Vec::new();

    let entries = match git_changed_files(root, &base_sha, &head_sha) {
        Ok(entries) => entries,
        Err(err) => {
            degraded.push(DiffCheckDegraded {
                code: "git_diff_failed".to_string(),
                path: None,
                reason: err.to_string(),
            });
            return Ok(DiffCheckReport {
                change,
                base_sha,
                head_sha,
                complete: false,
                cancelled: false,
                files_total: 0,
                files_checked: 0,
                files_skipped_non_source: 0,
                findings,
                degraded,
            });
        }
    };

    let files_total = entries.len();
    let mut files_checked = 0usize;
    let mut files_skipped_non_source = 0usize;
    let mut cancelled = false;
    let store_at_base = indexed_head.as_deref() == Some(base_sha.as_str());
    let store_at_head = indexed_head.as_deref() == Some(head_sha.as_str());
    // Caller evidence comes from the index. An index at neither end of the
    // range describes a third revision whose callers may exist at neither
    // endpoint, so no caller analysis runs and the report says why — once, and
    // only when the range changed a file that analysis would have read.
    let index_at_endpoint = store_at_base || store_at_head;

    // Keep track of changed paths to scope route shape findings cleanly when needed.
    let mut changed_eligible_paths: BTreeSet<String> = BTreeSet::new();

    for entry in &entries {
        if options.cancel.is_cancelled() {
            cancelled = true;
            degraded.push(DiffCheckDegraded {
                code: "cancelled".to_string(),
                path: None,
                reason: "diff-check cancelled before all changed files were analyzed".to_string(),
            });
            break;
        }

        let old_path = match &entry.kind {
            FileChangeKind::Renamed { old_path } => old_path.as_str(),
            _ => entry.path.as_str(),
        };
        let eligible = is_diff_check_eligible(&entry.path) || is_diff_check_eligible(old_path);
        if !eligible {
            files_skipped_non_source += 1;
            continue;
        }
        changed_eligible_paths.insert(entry.path.clone());
        files_checked += 1;
        if !index_at_endpoint {
            if files_checked == 1 {
                degraded.push(DiffCheckDegraded {
                    code: "index_not_at_endpoint".to_string(),
                    path: None,
                    reason: format!(
                        "the index was built at {}, neither the base {base_sha} nor the head \
                         {head_sha}; caller coverage is unavailable",
                        indexed_head
                            .as_deref()
                            .filter(|sha| !sha.is_empty())
                            .unwrap_or("an unknown commit")
                    ),
                });
            }
            continue;
        }

        // Check index coverage against the single store session.
        // - If store is built at HEAD: added/modified/renamed files must be indexed;
        //   deleted files legitimately no longer exist at HEAD.
        // - If store is built at base: modified/deleted/renamed files must be indexed;
        //   newly added files legitimately did not exist at base.
        let index_check_path = match (&entry.kind, store_at_base, store_at_head) {
            (FileChangeKind::Deleted, false, true) => None,
            (FileChangeKind::Added, true, false) => None,
            (FileChangeKind::Deleted, _, _) => Some(old_path),
            (FileChangeKind::Renamed { old_path }, true, false) => Some(old_path.as_str()),
            _ => Some(entry.path.as_str()),
        };
        if let Some(check_path) = index_check_path {
            if store.latest_extraction_for_path(check_path)?.is_none() {
                degraded.push(DiffCheckDegraded {
                    code: "file_not_indexed".to_string(),
                    path: Some(check_path.to_string()),
                    reason: format!(
                        "changed source file `{check_path}` is missing from the DevMap index"
                    ),
                });
                continue;
            }
        }

        // Read base source (empty for Added).
        let base_source = match &entry.kind {
            FileChangeKind::Added => String::new(),
            _ => match git_read_blob(root, &base_sha, old_path, devmap_extract::MAX_SOURCE_BYTES) {
                BlobRead::Content(src) => src,
                BlobRead::TooLarge { bytes } => {
                    degraded.push(DiffCheckDegraded {
                        code: "file_too_large".to_string(),
                        path: Some(old_path.to_string()),
                        reason: format!(
                            "base version of `{old_path}` is {bytes} bytes, exceeding MAX_SOURCE_BYTES ({})",
                            devmap_extract::MAX_SOURCE_BYTES
                        ),
                    });
                    continue;
                }
                BlobRead::Unreadable(reason) => {
                    degraded.push(DiffCheckDegraded {
                        code: "unreadable_source".to_string(),
                        path: Some(old_path.to_string()),
                        reason: format!("could not read base version of `{old_path}`: {reason}"),
                    });
                    continue;
                }
            },
        };

        // Read head source (empty for Deleted).
        let head_source = match &entry.kind {
            FileChangeKind::Deleted => String::new(),
            _ => match git_read_blob(
                root,
                &head_sha,
                &entry.path,
                devmap_extract::MAX_SOURCE_BYTES,
            ) {
                BlobRead::Content(src) => src,
                BlobRead::TooLarge { bytes } => {
                    degraded.push(DiffCheckDegraded {
                        code: "file_too_large".to_string(),
                        path: Some(entry.path.clone()),
                        reason: format!(
                            "head version of `{}` is {bytes} bytes, exceeding MAX_SOURCE_BYTES ({})",
                            entry.path,
                            devmap_extract::MAX_SOURCE_BYTES
                        ),
                    });
                    continue;
                }
                BlobRead::Unreadable(reason) => {
                    degraded.push(DiffCheckDegraded {
                        code: "unreadable_source".to_string(),
                        path: Some(entry.path.clone()),
                        reason: format!(
                            "could not read head version of `{}`: {reason}",
                            entry.path
                        ),
                    });
                    continue;
                }
            },
        };

        #[cfg(feature = "parse")]
        {
            analyze_file_with_parser(
                store,
                &entry.path,
                old_path,
                &entry.kind,
                &base_source,
                &head_source,
                store_at_base,
                options.min_confidence,
                &mut findings,
                &mut degraded,
            )?;
        }

        #[cfg(not(feature = "parse"))]
        {
            let _ = (&base_source, &head_source, store_at_base);
            degraded.push(DiffCheckDegraded {
                code: "parse_unavailable".to_string(),
                path: Some(entry.path.clone()),
                reason: "devmap-query was compiled without the `parse` feature".to_string(),
            });
        }
    }

    // Route shape-check pass over the same store session (if not cancelled).
    // A range that changed no eligible source file cannot have caused a route
    // mismatch, so it reports none rather than every pre-existing one.
    if !cancelled && !changed_eligible_paths.is_empty() {
        let degraded_before = degraded.len();
        run_route_shape_checks(
            store,
            root,
            &changed_eligible_paths,
            indexed_head.as_deref(),
            &head_sha,
            options,
            &mut findings,
            &mut degraded,
        )?;
        // The route phase stops short on cancellation in three places (the
        // graph load, the route scan, the checkout check) and records each as
        // a degraded row. A route phase left incomplete while the caller had
        // cancelled was cancelled, as the changed-file loop reports; a phase
        // that finished is not made incomplete by a late cancel.
        if degraded.len() > degraded_before && options.cancel.is_cancelled() {
            cancelled = true;
        }
    }

    findings.sort_by(|a, b| {
        (a.kind, &a.path, &a.qualified_name, &a.route).cmp(&(
            b.kind,
            &b.path,
            &b.qualified_name,
            &b.route,
        ))
    });
    degraded.sort_by(|a, b| (&a.code, &a.path, &a.reason).cmp(&(&b.code, &b.path, &b.reason)));

    let complete = degraded.is_empty() && !cancelled;
    Ok(DiffCheckReport {
        change,
        base_sha,
        head_sha,
        complete,
        cancelled,
        files_total,
        files_checked,
        files_skipped_non_source,
        findings,
        degraded,
    })
}

#[cfg(feature = "parse")]
#[allow(clippy::too_many_arguments)]
fn analyze_file_with_parser(
    store: &Store,
    path: &str,
    old_path: &str,
    kind: &FileChangeKind,
    base_source: &str,
    head_source: &str,
    store_at_base: bool,
    min_confidence: f32,
    findings: &mut Vec<DiffCheckFinding>,
    degraded: &mut Vec<DiffCheckDegraded>,
) -> Result<()> {
    let old_symbols: Vec<ExtractedSymbol> = if matches!(kind, FileChangeKind::Added) {
        Vec::new()
    } else {
        let old_ext = devmap_extract::extract_file(old_path, base_source);
        match &old_ext.parse_outcome {
            ParseOutcome::Failed { reason } | ParseOutcome::Skipped { reason } => {
                degraded.push(DiffCheckDegraded {
                    code: "parse_failed".to_string(),
                    path: Some(old_path.to_string()),
                    reason: format!(
                        "base version of `{old_path}` failed to parse cleanly: {reason}"
                    ),
                });
                return Ok(());
            }
            ParseOutcome::Partial { .. } => {
                degraded.push(DiffCheckDegraded {
                    code: "parse_failed".to_string(),
                    path: Some(old_path.to_string()),
                    reason: format!("base version of `{old_path}` parsed with syntax errors"),
                });
                return Ok(());
            }
            _ => {}
        }
        old_ext.symbols
    };

    let new_symbols: Vec<ExtractedSymbol> = if matches!(kind, FileChangeKind::Deleted) {
        Vec::new()
    } else {
        let new_ext = devmap_extract::extract_file(path, head_source);
        match &new_ext.parse_outcome {
            ParseOutcome::Failed { reason } | ParseOutcome::Skipped { reason } => {
                degraded.push(DiffCheckDegraded {
                    code: "parse_failed".to_string(),
                    path: Some(path.to_string()),
                    reason: format!("head version of `{path}` failed to parse cleanly: {reason}"),
                });
                return Ok(());
            }
            ParseOutcome::Partial { .. } => {
                degraded.push(DiffCheckDegraded {
                    code: "parse_failed".to_string(),
                    path: Some(path.to_string()),
                    reason: format!("head version of `{path}` parsed with syntax errors"),
                });
                return Ok(());
            }
            _ => {}
        }
        new_ext.symbols
    };

    let mut old_by_name: BTreeMap<&str, &ExtractedSymbol> = BTreeMap::new();
    for sym in &old_symbols {
        old_by_name.insert(sym.qualified_name.as_str(), sym);
    }
    let mut new_by_name: BTreeMap<&str, &ExtractedSymbol> = BTreeMap::new();
    for sym in &new_symbols {
        new_by_name.insert(sym.qualified_name.as_str(), sym);
    }

    // Same classification rules as StoreQueryEngine::preview (engine.rs:L3994-L4089).
    let mut at_risk: Vec<(&ExtractedSymbol, PreviewChange)> = Vec::new();

    for (qualified, now) in &new_by_name {
        if let Some(was) = old_by_name.get(qualified) {
            let declaration_moved = match (was.declaration_hash, now.declaration_hash) {
                (Some(a), Some(b)) => Some(a != b),
                _ => None,
            };
            let change = match declaration_moved {
                Some(true) => Some(PreviewChange::SignatureChanged),
                Some(false) | None => match (was.body_signature, now.body_signature) {
                    (Some(a), Some(b)) if a.exact != b.exact => {
                        if declaration_moved.is_none() {
                            Some(PreviewChange::Changed)
                        } else {
                            None
                        }
                    }
                    _ => None,
                },
            };
            if let Some(change) = change {
                at_risk.push((*now, change));
            }
        }
    }

    for (qualified, was) in &old_by_name {
        if !new_by_name.contains_key(qualified) {
            at_risk.push((*was, PreviewChange::Removed));
        }
    }

    if at_risk.is_empty() {
        return Ok(());
    }

    let at_risk_names: Vec<String> = at_risk
        .iter()
        .map(|(sym, _)| sym.qualified_name.clone())
        .collect();
    let exclude_file = if store_at_base { old_path } else { path };
    let page = store.callers_page(&at_risk_names, exclude_file, min_confidence)?;
    let (generation, caller_edges) = match page {
        Some(page) => (Some(page.generation), page.callers),
        None => (None, Vec::new()),
    };

    let mut callers_by_target: BTreeMap<String, Vec<PreviewCaller>> = BTreeMap::new();
    for edge in caller_edges {
        callers_by_target
            .entry(edge.target_symbol.clone())
            .or_default()
            .push(PreviewCaller {
                target_symbol: edge.target_symbol,
                caller_file: edge.source_file,
                caller_symbol: edge.source_symbol,
                confidence: edge.confidence,
            });
    }

    // When the store was indexed at HEAD (after removal), resolved edges to a
    // removed symbol no longer exist in `generation_edges`; dangling calls from
    // other files land in `generation_unresolved`. Query them in one batch.
    let removed_without_edges: Vec<(&ExtractedSymbol, String)> = if !store_at_base {
        at_risk
            .iter()
            .filter(|(sym, ch)| {
                *ch == PreviewChange::Removed
                    && !callers_by_target.contains_key(&sym.qualified_name)
                    && !sym.name.is_empty()
            })
            .map(|(sym, _)| (*sym, sym.name.clone()))
            .collect()
    } else {
        Vec::new()
    };

    if !removed_without_edges.is_empty() {
        if let Some(gen_id) = generation {
            let bare_names: Vec<String> = removed_without_edges
                .iter()
                .map(|(_, name)| name.clone())
                .collect();
            if let Some(unresolved_map) = store.unresolved_sites_naming(gen_id, &bare_names, 32)? {
                for (sym, bare_name) in &removed_without_edges {
                    if let Some((sites, _truncated)) = unresolved_map.get(bare_name) {
                        for site in sites {
                            if site.source_file == path || site.source_file == old_path {
                                continue;
                            }
                            if site.classification == "builtin" || site.classification == "external"
                            {
                                continue;
                            }
                            callers_by_target
                                .entry(sym.qualified_name.clone())
                                .or_default()
                                .push(PreviewCaller {
                                    target_symbol: sym.qualified_name.clone(),
                                    caller_file: site.source_file.clone(),
                                    caller_symbol: site.source_symbol.clone(),
                                    confidence: min_confidence,
                                });
                        }
                    }
                }
            }
        }
    }

    for (sym, change) in at_risk {
        let Some(broken_callers) = callers_by_target.remove(&sym.qualified_name) else {
            continue;
        };
        if broken_callers.is_empty() {
            continue;
        }
        let finding_kind = match change {
            PreviewChange::Removed => DiffCheckFindingKind::BreakingSymbolRemoved,
            PreviewChange::SignatureChanged | PreviewChange::Changed => {
                DiffCheckFindingKind::BreakingSignatureChanged
            }
            _ => continue,
        };
        let source_for_line = if change == PreviewChange::Removed {
            base_source
        } else {
            head_source
        };
        let start_line = sym.span.line_range(source_for_line).0;
        findings.push(DiffCheckFinding {
            kind: finding_kind,
            path: path.to_string(),
            line: Some(start_line),
            symbol: Some(sym.name.clone()),
            qualified_name: Some(sym.qualified_name.clone()),
            route: None,
            verb: None,
            broken_callers,
            missing_in_handler: Vec::new(),
        });
    }

    Ok(())
}

/// Why the route pass's graph input may not be the post-image at `head_sha`,
/// or `None` when it is. Routes and handlers come from the indexed graph, so
/// the index must have been built at `head_sha`.
fn route_index_unbound_reason(indexed_head: Option<&str>, head_sha: &str) -> Option<String> {
    if indexed_head == Some(head_sha) {
        return None;
    }
    Some(format!(
        "the index was built at {}, not at {head_sha}; route declarations and handlers \
         come from the index",
        indexed_head.unwrap_or("an unknown commit")
    ))
}

/// Why the route sources read from the checkout may not be the post-image at
/// `head_sha`, or `None` when they are: the checkout must be at `head_sha` and
/// none of `route_paths` (the declaration, handler and consumer files the pass
/// reads) may have changed in it since. Nor may an indexed file
/// (`graph_paths`) whose content at `head_sha` consumes a route in `mapped`:
/// an edit that drops its call, or deletes it, takes it out of the consumer
/// set read from the checkout although it is a consumer at `head_sha`.
///
/// Each such file costs a head-blob read (each at most
/// `MAX_SOURCE_BYTES`). At most `max_head_reads` are made, reading at most
/// `max_head_bytes` in all (a blob over what is left is refused on the size
/// git reports, before its content is read), and `cancel` is checked before
/// each; a check
/// stopped early has not verified the binding and says so, rather than
/// reporting the checkout as bound.
#[allow(clippy::too_many_arguments)]
fn route_checkout_unbound_reason(
    root: &Path,
    head_sha: &str,
    route_paths: &BTreeSet<&str>,
    graph_paths: &BTreeSet<&str>,
    mapped: &serde_json::Value,
    cancel: &Cancel,
    max_head_reads: usize,
    max_head_bytes: u64,
) -> Option<String> {
    let checkout_head = match git_rev_parse(root, "HEAD") {
        Ok(sha) => sha,
        Err(err) => return Some(format!("could not resolve the checkout's HEAD: {err}")),
    };
    if checkout_head != head_sha {
        return Some(format!(
            "the checkout is at {checkout_head}, not at {head_sha}; route sources are read \
             from the checkout"
        ));
    }
    let out = match run_git(
        root,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        GIT_BOUNDS.stdout_cap,
    ) {
        Ok(out) if out.status.success() && !out.stdout_truncated => out,
        Ok(out) => {
            return Some(format!(
                "could not list uncommitted changes in the checkout: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
        Err(err) => {
            return Some(format!(
                "could not list uncommitted changes in the checkout: {err}"
            ))
        }
    };
    let mut head_reads = 0usize;
    let mut head_bytes = 0u64;
    let mut tokens = out.stdout.split(|&b| b == 0).filter(|tok| !tok.is_empty());
    while let Some(entry) = tokens.next() {
        if entry.len() < 4 {
            continue;
        }
        let path = String::from_utf8_lossy(&entry[3..]).into_owned();
        // A rename or copy entry is followed by its source path.
        let source = if matches!(entry[0], b'R' | b'C') {
            tokens
                .next()
                .map(|tok| String::from_utf8_lossy(tok).into_owned())
        } else {
            None
        };
        for candidate in std::iter::once(path).chain(source) {
            if route_paths.contains(candidate.as_str()) {
                return Some(format!(
                    "route file `{candidate}` has uncommitted changes in the checkout; route \
                     sources are read from the checkout, not from {head_sha}"
                ));
            }
            if !graph_paths.contains(candidate.as_str()) {
                continue;
            }
            if cancel.is_cancelled() {
                return Some(
                    "the checkout check was cancelled before every uncommitted indexed file \
                     was compared with the head; the route inputs' binding is unverified"
                        .to_string(),
                );
            }
            if head_reads >= max_head_reads || head_bytes >= max_head_bytes {
                return Some(format!(
                    "the uncommitted indexed files need more reads at {head_sha} than the \
                     route scan left ({max_head_reads} files, {max_head_bytes} bytes); the \
                     route inputs' binding is unverified"
                ));
            }
            head_reads += 1;
            let left = max_head_bytes - head_bytes;
            // Read no more than the budget has left, nor more than one source
            // file may hold: a blob over either is refused before its content
            // is read.
            let limit = left.min(devmap_extract::MAX_SOURCE_BYTES);
            let head_consumer = match git_read_blob(root, head_sha, &candidate, limit) {
                BlobRead::Content(text) => {
                    head_bytes += text.len() as u64;
                    text_may_consume_mapped_route(&text, mapped)
                }
                // Within the per-file cap, so over only what the budget left.
                BlobRead::TooLarge { bytes } if bytes <= devmap_extract::MAX_SOURCE_BYTES => {
                    return Some(format!(
                        "`{candidate}` at {head_sha} is {bytes} bytes, larger than the {left} \
                         bytes the route scan left; the route inputs' binding is unverified"
                    ));
                }
                // Unread at the head, it may have been a consumer there.
                BlobRead::TooLarge { .. } | BlobRead::Unreadable(_) => true,
            };
            if head_consumer {
                return Some(format!(
                    "`{candidate}` calls a mapped route at {head_sha} and has uncommitted \
                     changes in the checkout; route consumers are read from the checkout"
                ));
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn run_route_shape_checks(
    store: &Store,
    root: &Path,
    changed_paths: &BTreeSet<String>,
    indexed_head: Option<&str>,
    head_sha: &str,
    options: &DiffCheckOptions,
    findings: &mut Vec<DiffCheckFinding>,
    degraded: &mut Vec<DiffCheckDegraded>,
) -> Result<()> {
    // Unbound inputs describe some other revision, so a mismatch read from
    // them is not a finding of this range: record why and emit nothing.
    if let Some(reason) = route_index_unbound_reason(indexed_head, head_sha) {
        degraded.push(DiffCheckDegraded {
            code: "route_inputs_unbound".to_string(),
            path: None,
            reason,
        });
        return Ok(());
    }
    let graph = match graph_core_for_store_cancellable(store, &options.cancel) {
        Ok(graph) => graph,
        Err(err) => {
            if options.cancel.is_cancelled() {
                degraded.push(DiffCheckDegraded {
                    code: "cancelled".to_string(),
                    path: None,
                    reason: "route shape check cancelled".to_string(),
                });
                return Ok(());
            }
            degraded.push(DiffCheckDegraded {
                code: "route_graph_unavailable".to_string(),
                path: None,
                reason: format!("could not load code graph for route shape check: {err}"),
            });
            return Ok(());
        }
    };

    let budget = ScanBudget {
        max_files: options.max_route_files,
        max_file_bytes: options.max_route_file_bytes,
        cancel: options.cancel.clone(),
        ..ScanBudget::default()
    };
    let mapped = route_map(root, &graph, &budget);
    // The checkout check below spends what this scan left of its budget.
    let scan = &mapped["scan"];
    let files_left = scan["files_attempted"]
        .as_u64()
        .and_then(|used| usize::try_from(used).ok())
        .map_or(0, |used| budget.file_limit().saturating_sub(used));
    let bytes_left = scan["source_bytes_read"].as_u64().map_or(0, |used| {
        crate::api_routes::SOURCE_BYTES_LIMIT.saturating_sub(used)
    });
    let routes_count = mapped["routes"].as_array().map(Vec::len).unwrap_or(0);
    if routes_count == 0 {
        return Ok(());
    }

    let checked = shape_check_over(&mapped, None);
    let scan_complete = checked["scan"]["complete"].as_bool().unwrap_or(false);
    if !scan_complete {
        degraded.push(DiffCheckDegraded {
            code: "route_scan_incomplete".to_string(),
            path: None,
            reason: "route shape check scan did not complete within budget or encountered unreadable files".to_string(),
        });
    }

    // Build route_id -> handler file paths map from `mapped["routes"]`.
    let mut route_files: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for route in mapped["routes"].as_array().into_iter().flatten() {
        let Some(route_id) = route["id"].as_str() else {
            continue;
        };
        let mut files = Vec::new();
        for handler in route["handlers"].as_array().into_iter().flatten() {
            if let Some(p) = handler["file"]
                .as_str()
                .or_else(|| handler["path"].as_str())
            {
                files.push(p.to_string());
            }
        }
        for consumer in route["consumers"].as_array().into_iter().flatten() {
            if let Some(p) = consumer["path"].as_str() {
                files.push(p.to_string());
            }
        }
        // The declaring file: a registration change can rebind the route to
        // another handler without touching the handler or the client.
        if let Some(p) = route["file"].as_str() {
            files.push(p.to_string());
        }
        route_files.insert(route_id.to_string(), files);
    }

    // The checkout is read only for the routes in the graph, so only their
    // files can make it disagree with `head_sha`. Unbound, the mismatches
    // below are not the head's, so none is emitted.
    let route_paths: BTreeSet<&str> = route_files.values().flatten().map(String::as_str).collect();
    let graph_paths: BTreeSet<&str> = graph["nodes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|node| node["path"].as_str())
        .filter(|path| !path.is_empty())
        .collect();
    if let Some(reason) = route_checkout_unbound_reason(
        root,
        head_sha,
        &route_paths,
        &graph_paths,
        &mapped,
        &options.cancel,
        files_left,
        bytes_left,
    ) {
        degraded.push(DiffCheckDegraded {
            code: "route_inputs_unbound".to_string(),
            path: None,
            reason,
        });
        return Ok(());
    }

    for mismatch in checked["mismatches"].as_array().into_iter().flatten() {
        let route_id = mismatch["route_id"].as_str().unwrap_or_default();
        let route_path = mismatch["route"].as_str().unwrap_or_default();
        let verb = mismatch["verb"].as_str().unwrap_or("ANY");
        let missing: Vec<String> = mismatch["missing_in_handler"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect();
        if missing.is_empty() {
            continue;
        }
        let files = route_files.get(route_id);
        // Only a route whose declaration, handler or consumer the range
        // changed is attributable to it.
        let touches_diff = files.is_some_and(|fs| fs.iter().any(|p| changed_paths.contains(p)));
        if !touches_diff {
            continue;
        }
        let finding_path = files
            .and_then(|fs| {
                fs.iter()
                    .find(|p| changed_paths.contains(*p))
                    .or(fs.first())
            })
            .cloned()
            .unwrap_or_default();
        findings.push(DiffCheckFinding {
            kind: DiffCheckFindingKind::ApiShapeMismatch,
            path: finding_path,
            line: None,
            symbol: None,
            qualified_name: None,
            route: Some(route_path.to_string()),
            verb: Some(verb.to_string()),
            broken_callers: Vec::new(),
            missing_in_handler: missing,
        });
    }

    Ok(())
}

// Split rather than `#[cfg(all(test, feature = "parse"))]`: the kernel's
// runner audit (`every_child_process_in_the_kernel_goes_through_the_runner`)
// recognises a test module by its `#[cfg(test)]` line, and these tests spawn
// git for their fixtures, which is legitimate.
#[cfg(test)]
#[cfg(feature = "parse")]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::process::Command;

    fn run_git(repo: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn init_repo() -> (PathBuf, String) {
        let dir = std::env::temp_dir().join(format!(
            "devmap_diff_check_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.name", "Test"]);
        run_git(&dir, &["config", "user.email", "test@example.com"]);
        (dir.clone(), dir.to_string_lossy().into_owned())
    }

    fn build_store(repo: &Path, files: &[(&str, &str)], head_sha: &str) -> Store {
        let db = repo.join(".devmap-test.sqlite");
        let _ = fs::remove_file(&db);
        let store = Store::open(&db).expect("open store");
        let extractions: Vec<_> = files
            .iter()
            .map(|(p, src)| devmap_extract::extract_file(p, src))
            .collect();
        let mut resolver = devmap_resolve::Resolver::new();
        resolver.index_extractions(&extractions);
        let resolved = resolver.resolve_all(&extractions).expect("resolve");
        let analysis = devmap_analyze::analyze(&extractions, &resolved);
        store
            .save_generation_with_metadata(
                &extractions,
                &resolved,
                &analysis,
                devmap_store::GenerationWriteOpts {
                    repo_root: Some(repo.to_string_lossy().into_owned()),
                    ..Default::default()
                },
                head_sha,
            )
            .expect("write generation");
        store
    }

    #[test]
    fn diff_check_analyzes_50_file_range_and_detects_breaking_changes() {
        let (repo, _) = init_repo();
        let mut base_files: Vec<(String, String)> = Vec::new();
        for i in 0..48 {
            let path = format!("src/mod_{i:02}.py");
            let content = format!("def helper_{i:02}(x):\n    return x + {i}\n");
            fs::create_dir_all(repo.join("src")).unwrap();
            fs::write(repo.join(&path), &content).unwrap();
            base_files.push((path, content));
        }
        let lib_base = "def keep_sig(a):\n    return a + 1\n\ndef drop_me(x):\n    return x * 2\n";
        let caller_base = "from lib import keep_sig, drop_me\n\ndef run():\n    return keep_sig(1) + drop_me(2)\n";
        fs::write(repo.join("lib.py"), lib_base).unwrap();
        fs::write(repo.join("caller.py"), caller_base).unwrap();
        base_files.push(("lib.py".into(), lib_base.into()));
        base_files.push(("caller.py".into(), caller_base.into()));

        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        // Modify all 48 helper files (body-only change, non-breaking) + break lib.py + touch caller.py comment.
        let mut head_files: Vec<(String, String)> = Vec::new();
        for i in 0..48 {
            let path = format!("src/mod_{i:02}.py");
            let content = format!("def helper_{i:02}(x):\n    return x + {i} + 1\n");
            fs::write(repo.join(&path), &content).unwrap();
            head_files.push((path, content));
        }
        let lib_head = "def keep_sig(a, b):\n    return a + b\n";
        let caller_head = "# touched\nfrom lib import keep_sig, drop_me\n\ndef run():\n    return keep_sig(1) + drop_me(2)\n";
        fs::write(repo.join("lib.py"), lib_head).unwrap();
        fs::write(repo.join("caller.py"), caller_head).unwrap();
        head_files.push(("lib.py".into(), lib_head.into()));
        head_files.push(("caller.py".into(), caller_head.into()));

        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "head"]);
        let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        let refs: Vec<(&str, &str)> = head_files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_str()))
            .collect();
        let store = build_store(&repo, &refs, &head_sha);

        let report =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(report.complete, "degraded: {:?}", report.degraded);
        assert_eq!(report.files_checked, 50);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == DiffCheckFindingKind::BreakingSignatureChanged
                    && f.symbol.as_deref() == Some("keep_sig")),
            "expected BreakingSignatureChanged for keep_sig, got {:?}; callers={:?}",
            report.findings,
            store
                .callers_page(&["lib.py::keep_sig".to_string()], "lib.py", 0.0)
                .unwrap()
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.kind == DiffCheckFindingKind::BreakingSymbolRemoved
                    && f.symbol.as_deref() == Some("drop_me")),
            "expected BreakingSymbolRemoved for drop_me, got {:?}",
            report.findings
        );

        let _ = fs::remove_dir_all(&repo);
    }

    const ROUTE_HANDLERS: &str = "export function meFull() {\n  return { name: 'x', nickname: 'y' };\n}\n\nexport function meShort() {\n  return { name: 'x' };\n}\n";
    const ROUTE_CLIENT: &str =
        "const res = await fetch('/api/me');\nconst data = await res.json();\nshow(data.nickname);\n";

    fn route_server(handler: &str) -> String {
        format!(
            "import express from 'express';\nimport {{ meFull, meShort }} from './handlers';\nconst app = express();\napp.get('/api/me', {handler});\n"
        )
    }

    fn write_and_commit(repo: &Path, files: &[(&str, &str)], message: &str) -> String {
        for (path, content) in files {
            let full = repo.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, content).unwrap();
        }
        run_git(repo, &["add", "."]);
        run_git(repo, &["commit", "-m", message]);
        run_git(repo, &["rev-parse", "HEAD"])
    }

    fn api_shape_findings(report: &DiffCheckReport) -> Vec<&DiffCheckFinding> {
        report
            .findings
            .iter()
            .filter(|f| f.kind == DiffCheckFindingKind::ApiShapeMismatch)
            .collect()
    }

    /// A range that changes only prose cannot have caused a route mismatch
    /// that already existed at its base.
    #[test]
    fn a_docs_only_range_reports_no_pre_existing_route_mismatch() {
        let (repo, _) = init_repo();
        let server = route_server("meShort");
        let base_sha = write_and_commit(
            &repo,
            &[
                ("server.ts", &server),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
                ("README.md", "# fixture\n"),
            ],
            "base",
        );
        let head_sha = write_and_commit(&repo, &[("README.md", "# fixture, edited\n")], "docs");
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &head_sha,
        );

        let report =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert_eq!(report.files_checked, 0);
        assert!(
            api_shape_findings(&report).is_empty(),
            "a README-only range must not report route mismatches: {:?}",
            report.findings
        );

        let _ = fs::remove_dir_all(&repo);
    }

    /// Rebinding a route to another handler in its registration file is a
    /// change to that route even when the handler and client are untouched.
    #[test]
    fn a_registration_only_change_reports_the_route_mismatch_it_introduced() {
        let (repo, _) = init_repo();
        let base_sha = write_and_commit(
            &repo,
            &[
                ("server.ts", &route_server("meFull")),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            "base",
        );
        let server_head = route_server("meShort");
        let head_sha = write_and_commit(&repo, &[("server.ts", &server_head)], "rebind");
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server_head),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &head_sha,
        );

        let report =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        let shape = api_shape_findings(&report);
        assert_eq!(shape.len(), 1, "findings: {:?}", report.findings);
        assert_eq!(shape[0].path, "server.ts");
        assert_eq!(shape[0].missing_in_handler, vec!["nickname".to_string()]);
        assert!(report.complete, "degraded: {:?}", report.degraded);

        let _ = fs::remove_dir_all(&repo);
    }

    /// The route pass reads routes from the index and sources from the
    /// checkout. When either is not the requested head, the report must not
    /// claim to be complete.
    #[test]
    fn route_inputs_not_at_the_requested_head_mark_the_report_incomplete() {
        let (repo, _) = init_repo();
        let base_sha = write_and_commit(
            &repo,
            &[
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            "base",
        );
        let server = route_server("meShort");
        let head_sha = write_and_commit(&repo, &[("server.ts", &server)], "add route");

        // Store indexed at base, explicit head: the added route is not in it.
        let store = build_store(
            &repo,
            &[
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &base_sha,
        );
        let options = DiffCheckOptions {
            head: Some(head_sha.clone()),
            ..DiffCheckOptions::default()
        };
        let report = diff_check_store(&store, &repo, &base_sha, &options).unwrap();
        assert!(!report.complete, "report: {report:?}");
        assert!(
            report
                .degraded
                .iter()
                .any(|d| d.code == "route_inputs_unbound"),
            "degraded: {:?}",
            report.degraded
        );
        drop(store);

        // Store indexed at head, but the checkout edits an indexed file.
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &head_sha,
        );
        let clean =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(clean.complete, "degraded: {:?}", clean.degraded);
        assert_eq!(api_shape_findings(&clean).len(), 1, "{:?}", clean.findings);

        fs::write(
            repo.join("web/app.ts"),
            "const res = await fetch('/api/me');\nconst data = await res.json();\nshow(data.name);\n",
        )
        .unwrap();
        let dirty =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(!dirty.complete, "report: {dirty:?}");
        assert!(
            dirty
                .degraded
                .iter()
                .any(|d| d.code == "route_inputs_unbound" && d.reason.contains("web/app.ts")),
            "degraded: {:?}",
            dirty.degraded
        );

        let _ = fs::remove_dir_all(&repo);
    }

    /// Unbound route inputs describe something other than `head_sha`, so a
    /// mismatch read from them is not a finding of the range: the pass keeps
    /// the `route_inputs_unbound` diagnostic and emits no route findings.
    #[test]
    fn unbound_route_inputs_emit_no_route_findings() {
        let (repo, _) = init_repo();
        let base_sha = write_and_commit(
            &repo,
            &[
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            "base",
        );
        let server = route_server("meShort");
        let head_sha = write_and_commit(&repo, &[("server.ts", &server)], "add route");
        let assert_unbound_without_findings = |report: &DiffCheckReport| {
            assert!(!report.complete, "report: {report:?}");
            assert!(
                report
                    .degraded
                    .iter()
                    .any(|d| d.code == "route_inputs_unbound"),
                "degraded: {:?}",
                report.degraded
            );
            assert!(
                api_shape_findings(report).is_empty(),
                "unbound route inputs must not produce findings: {:?}",
                report.findings
            );
        };

        // The index was not built at the head: its routes and handlers are
        // not the head's, so a mismatch over them is not evidence.
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &base_sha,
        );
        let options = DiffCheckOptions {
            head: Some(head_sha.clone()),
            ..DiffCheckOptions::default()
        };
        let stale = diff_check_store(&store, &repo, &base_sha, &options).unwrap();
        assert_unbound_without_findings(&stale);
        drop(store);

        // The index is at a head whose client reads only `name`, but an
        // uncommitted edit in the checkout reads the missing `nickname`.
        let client_head =
            "const res = await fetch('/api/me');\nconst data = await res.json();\nshow(data.name);\n";
        let head_sha = write_and_commit(&repo, &[("web/app.ts", client_head)], "read name");
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", client_head),
            ],
            &head_sha,
        );
        let clean =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(clean.complete, "degraded: {:?}", clean.degraded);
        assert!(
            api_shape_findings(&clean).is_empty(),
            "{:?}",
            clean.findings
        );

        fs::write(repo.join("web/app.ts"), ROUTE_CLIENT).unwrap();
        let dirty =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert_unbound_without_findings(&dirty);

        let _ = fs::remove_dir_all(&repo);
    }

    /// Each dirty indexed file costs a head-blob read. A cancelled check, or
    /// one that runs out of reads, has not verified the binding and must say
    /// so rather than report the checkout as bound.
    #[test]
    fn an_unfinished_checkout_check_reports_the_binding_unverified() {
        let (repo, _) = init_repo();
        let head_sha = write_and_commit(
            &repo,
            &[
                ("a.ts", "export const a = 1;\n"),
                ("b.ts", "export const b = 2;\n"),
            ],
            "head",
        );
        fs::write(repo.join("a.ts"), "export const a = 3;\n").unwrap();
        fs::write(repo.join("b.ts"), "export const b = 4;\n").unwrap();
        let route_paths = BTreeSet::new();
        let graph_paths: BTreeSet<&str> = ["a.ts", "b.ts"].into_iter().collect();
        let mapped = serde_json::json!({"routes": [{"path": "/api/me", "verb": "GET"}]});
        let check = |cancel: &Cancel, max_head_reads: usize, max_head_bytes: u64| {
            route_checkout_unbound_reason(
                &repo,
                &head_sha,
                &route_paths,
                &graph_paths,
                &mapped,
                cancel,
                max_head_reads,
                max_head_bytes,
            )
        };

        // Neither file consumes a route at the head: verified, bound.
        assert_eq!(check(&Cancel::new(), 10, u64::MAX), None);

        let cancelled = Cancel::new();
        cancelled.cancel();
        let reason =
            check(&cancelled, 10, u64::MAX).expect("a cancelled check is not a bound checkout");
        assert!(reason.contains("unverified"), "{reason}");

        let reason =
            check(&Cancel::new(), 1, u64::MAX).expect("an exhausted check is not a bound checkout");
        assert!(reason.contains("unverified"), "{reason}");

        // Each head blob is 20 bytes: 40 bytes verify both, fewer do not.
        assert_eq!(check(&Cancel::new(), 10, 40), None);
        for bytes in [0, 20, 39] {
            let reason = check(&Cancel::new(), 10, bytes)
                .expect("a check out of bytes is not a bound checkout");
            assert!(reason.contains("unverified"), "{bytes} bytes: {reason}");
        }

        let _ = fs::remove_dir_all(&repo);
    }

    /// `git_read_blob` refuses a blob over its limit on the size git reports,
    /// without reading the content: the refusal carries the blob's full size,
    /// where a content read capped at the limit could report at most limit + 1.
    #[test]
    fn git_read_blob_refuses_a_blob_over_its_limit_before_reading_it() {
        let (repo, _) = init_repo();
        let big = "x".repeat(10_000);
        let head_sha = write_and_commit(
            &repo,
            &[("big.txt", &big), ("one.txt", "y"), ("empty.txt", "")],
            "head",
        );
        let read = |path: &str, limit: u64| git_read_blob(&repo, &head_sha, path, limit);

        for limit in [0, 1, 100, 9_999] {
            match read("big.txt", limit) {
                BlobRead::TooLarge { bytes } => assert_eq!(bytes, 10_000, "limit {limit}"),
                _ => panic!("limit {limit}: a 10000-byte blob is over it"),
            }
        }
        for limit in [10_000, devmap_extract::MAX_SOURCE_BYTES, u64::MAX] {
            match read("big.txt", limit) {
                BlobRead::Content(text) => assert_eq!(text, big, "limit {limit}"),
                _ => panic!("limit {limit}: a 10000-byte blob fits"),
            }
        }
        // A limit of 0 still reads an empty blob and refuses a one-byte one.
        assert!(matches!(read("empty.txt", 0), BlobRead::Content(text) if text.is_empty()));
        assert!(matches!(
            read("one.txt", 0),
            BlobRead::TooLarge { bytes: 1 }
        ));
        assert!(matches!(read("one.txt", 1), BlobRead::Content(text) if text == "y"));

        let _ = fs::remove_dir_all(&repo);
    }

    /// The size `git cat-file -s` reports decides a read before any content
    /// is read. A valid size at or under the limit goes on to the read; one
    /// over it is `TooLarge`. Output that is not a usable size (empty, not a
    /// decimal number, out of range, or cut off) is `Unreadable`: the blob is
    /// unverified, and its content is never read with no bound on its size.
    #[test]
    fn a_blob_size_git_did_not_report_usably_is_refused_before_reading() {
        let decide = |stdout: &[u8], truncated: bool, limit: u64| {
            blob_size_refusal(stdout, truncated, limit)
        };
        // Valid sizes, as git prints them and with surrounding whitespace.
        assert!(decide(b"99\n", false, 100).is_none());
        assert!(decide(b"100\n", false, 100).is_none());
        assert!(decide(b"  100 \r\n", false, 100).is_none());
        assert!(decide(b"0\n", false, 0).is_none());
        assert!(matches!(
            decide(b"101\n", false, 100),
            Some(BlobRead::TooLarge { bytes: 101 })
        ));
        assert!(matches!(
            decide(b"18446744073709551615\n", false, u64::MAX - 1),
            Some(BlobRead::TooLarge { bytes: u64::MAX })
        ));
        assert!(decide(b"18446744073709551615\n", false, u64::MAX).is_none());

        // Not a usable size, whatever the limit.
        let unusable: [(&[u8], bool); 11] = [
            (b"", false),
            (b"\n", false),
            (b"abc\n", false),
            (b"12abc\n", false),
            (b"12 34\n", false),
            (b"-5\n", false),
            (b"+5\n", false),
            (b"18446744073709551616\n", false),
            (b"\xff\xfe\n", false),
            // Cut off by the stdout cap: even a number that parses is partial.
            (b"5", true),
            (b"5\n", true),
        ];
        for (stdout, truncated) in unusable {
            for limit in [0, 5, u64::MAX] {
                match decide(stdout, truncated, limit) {
                    Some(BlobRead::Unreadable(reason)) => {
                        assert!(reason.contains("unverified"), "{stdout:?}: {reason}");
                    }
                    _ => panic!("{stdout:?} (truncated {truncated}) at limit {limit} is no size"),
                }
            }
        }
    }

    /// A head blob over the bytes the checkout check has left is refused on
    /// the size git reports, before its content is read. The reason names
    /// the blob's full size, which only the size query knows: a content read
    /// capped at the remaining budget could report at most one byte past it.
    #[test]
    fn a_head_blob_over_the_remaining_bytes_is_refused_before_it_is_read() {
        let (repo, _) = init_repo();
        let big = format!("export const big = \"{}\";\n", "x".repeat(10_000));
        let big_len = big.len() as u64;
        let head_sha = write_and_commit(&repo, &[("big.ts", &big)], "head");
        fs::write(repo.join("big.ts"), "export const big = 1;\n").unwrap();
        let route_paths = BTreeSet::new();
        let graph_paths: BTreeSet<&str> = ["big.ts"].into_iter().collect();
        let mapped = serde_json::json!({"routes": [{"path": "/api/me", "verb": "GET"}]});
        let check = |max_head_bytes: u64| {
            route_checkout_unbound_reason(
                &repo,
                &head_sha,
                &route_paths,
                &graph_paths,
                &mapped,
                &Cancel::new(),
                10,
                max_head_bytes,
            )
        };

        // Room for the whole blob: read, no route consumer, bound.
        assert_eq!(check(big_len), None);

        for budget in [1, 100, big_len - 1] {
            let reason = check(budget).expect("a blob over the budget is not a bound checkout");
            assert!(reason.contains("unverified"), "{budget} bytes: {reason}");
            assert!(
                reason.contains(&format!("is {big_len} bytes")),
                "{budget} bytes: the refusal must come from the size query: {reason}"
            );
        }

        let _ = fs::remove_dir_all(&repo);
    }

    /// The checkout check spends what the route scan left of its file
    /// budget. A scan that used every file it was allowed leaves no head-blob
    /// read for a dirty indexed file, so the binding is unverified rather
    /// than bound.
    #[test]
    fn a_route_scan_that_used_its_file_budget_leaves_no_checkout_reads() {
        let (repo, _) = init_repo();
        let server = route_server("meShort");
        let files: [(&str, &str); 4] = [
            ("server.ts", &server),
            ("handlers.ts", ROUTE_HANDLERS),
            ("web/app.ts", ROUTE_CLIENT),
            ("util.ts", "export const u = 1;\n"),
        ];
        let head_sha = write_and_commit(&repo, &files, "head");
        let store = build_store(&repo, &files, &head_sha);
        // Dirty, indexed, and no route consumer at the head: verifying it
        // takes one head-blob read.
        fs::write(repo.join("util.ts"), "export const u = 2;\n").unwrap();

        // The route scan reads all four indexed files and stops exactly at its cap.
        let options = DiffCheckOptions {
            max_route_files: files.len(),
            ..DiffCheckOptions::default()
        };
        let mut findings = Vec::new();
        let mut degraded = Vec::new();
        let changed = BTreeSet::new();
        run_route_shape_checks(
            &store,
            &repo,
            &changed,
            Some(&head_sha),
            &head_sha,
            &options,
            &mut findings,
            &mut degraded,
        )
        .unwrap();
        assert!(
            !degraded.iter().any(|d| d.code == "route_scan_incomplete"),
            "the scan itself fit its budget: {degraded:?}"
        );
        assert!(
            degraded
                .iter()
                .any(|d| d.code == "route_inputs_unbound" && d.reason.contains("unverified")),
            "degraded: {degraded:?}"
        );
        assert!(findings.is_empty(), "{findings:?}");

        // With room left after the scan, the same read verifies the binding.
        let options = DiffCheckOptions {
            max_route_files: files.len() + 1,
            ..DiffCheckOptions::default()
        };
        let mut findings = Vec::new();
        let mut degraded = Vec::new();
        run_route_shape_checks(
            &store,
            &repo,
            &changed,
            Some(&head_sha),
            &head_sha,
            &options,
            &mut findings,
            &mut degraded,
        )
        .unwrap();
        assert!(
            !degraded.iter().any(|d| d.code == "route_inputs_unbound"),
            "degraded: {degraded:?}"
        );

        drop(store);
        let _ = fs::remove_dir_all(&repo);
    }

    /// Cancellation the route phase observes (here, while it loads the graph,
    /// after every changed file was analysed) leaves the report incomplete and
    /// must say it was cancelled, as the changed-file loop does.
    #[test]
    fn cancellation_in_the_route_phase_marks_the_report_cancelled() {
        let (repo, _) = init_repo();
        let base_sha = write_and_commit(
            &repo,
            &[
                ("server.ts", &route_server("meFull")),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            "base",
        );
        let server_head = route_server("meShort");
        let head_sha = write_and_commit(&repo, &[("server.ts", &server_head)], "rebind");
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server_head),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &head_sha,
        );

        // The changed-file loop reads the flag without `check`, so the first
        // `check` is the route phase's graph load: trip the flag there.
        let flag = Cancel::new();
        let trip = flag.clone();
        let options = DiffCheckOptions {
            cancel: flag.with_check_probe(move || trip.cancel()),
            ..DiffCheckOptions::default()
        };
        let report = diff_check_store(&store, &repo, &base_sha, &options).unwrap();
        assert_eq!(report.files_checked, report.files_total, "{report:?}");
        assert!(!report.complete, "{report:?}");
        assert!(report.cancelled, "{report:?}");
        assert!(
            report.degraded.iter().any(|d| d.code == "cancelled"),
            "{report:?}"
        );
        assert!(api_shape_findings(&report).is_empty(), "{report:?}");

        let _ = fs::remove_dir_all(&repo);
    }

    /// A file that consumed a route at `head_sha` is a route input even when
    /// the checkout's uncommitted edit removed the call or deleted the file:
    /// the consumer set read from the checkout no longer describes the head,
    /// so a head mismatch could vanish while the report claims completeness.
    #[test]
    fn a_dirty_checkout_that_drops_a_head_consumer_marks_the_report_incomplete() {
        let (repo, _) = init_repo();
        let base_sha = write_and_commit(
            &repo,
            &[
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            "base",
        );
        let server = route_server("meShort");
        let head_sha = write_and_commit(&repo, &[("server.ts", &server)], "add route");
        let store = build_store(
            &repo,
            &[
                ("server.ts", &server),
                ("handlers.ts", ROUTE_HANDLERS),
                ("web/app.ts", ROUTE_CLIENT),
            ],
            &head_sha,
        );
        let clean =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(clean.complete, "degraded: {:?}", clean.degraded);
        assert_eq!(api_shape_findings(&clean).len(), 1, "{:?}", clean.findings);

        let assert_unbound = |report: &DiffCheckReport| {
            assert!(!report.complete, "report: {report:?}");
            assert!(
                report
                    .degraded
                    .iter()
                    .any(|d| d.code == "route_inputs_unbound" && d.reason.contains("web/app.ts")),
                "degraded: {:?}",
                report.degraded
            );
        };

        // The edit removes the fetch: the file is no longer a consumer in the
        // checkout, but it was one at the head.
        fs::write(repo.join("web/app.ts"), "show('static');\n").unwrap();
        let dropped =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert_unbound(&dropped);

        // The file is deleted outright.
        fs::remove_file(repo.join("web/app.ts")).unwrap();
        let deleted =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert_unbound(&deleted);

        let _ = fs::remove_dir_all(&repo);
    }

    /// The checkout is read only for the routes already in the graph. In a
    /// repository with no routes, an uncommitted edit to an indexed file
    /// cannot change the route pass, so it must not degrade the report.
    #[test]
    fn a_dirty_checkout_without_routes_keeps_the_report_complete() {
        let (repo, _) = init_repo();
        let lib_base = "def keep(a):\n    return a + 1\n";
        let base_sha = write_and_commit(&repo, &[("lib.py", lib_base)], "base");
        let lib_head = "def keep(a):\n    return a + 2\n";
        let head_sha = write_and_commit(&repo, &[("lib.py", lib_head)], "head");
        let store = build_store(&repo, &[("lib.py", lib_head)], &head_sha);

        fs::write(repo.join("lib.py"), "def keep(a):\n    return a + 3\n").unwrap();
        let report =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(report.complete, "degraded: {:?}", report.degraded);
        assert!(
            !report
                .degraded
                .iter()
                .any(|d| d.code == "route_inputs_unbound"),
            "degraded: {:?}",
            report.degraded
        );

        let _ = fs::remove_dir_all(&repo);
    }

    /// Caller evidence comes from the index. An index built at neither end of
    /// the range describes a third revision: its callers may not exist at the
    /// base or the head, so they are not evidence of a break in this range.
    #[test]
    fn an_index_at_neither_endpoint_is_not_caller_evidence() {
        let (repo, _) = init_repo();
        let lib = "def keep():\n    return 1\n\ndef drop_me(x):\n    return x * 2\n";
        let caller_then = "from lib import drop_me\n\ndef run():\n    return drop_me(2)\n";
        let unrelated_sha = write_and_commit(
            &repo,
            &[("lib.py", lib), ("caller.py", caller_then)],
            "unrelated",
        );
        let caller_now = "def run():\n    return 2\n";
        let base_sha = write_and_commit(&repo, &[("caller.py", caller_now)], "base");
        let lib_head = "def keep():\n    return 1\n";
        let head_sha = write_and_commit(&repo, &[("lib.py", lib_head)], "head");

        // The index is at the commit before the base, where caller.py still
        // calls drop_me; by the base it no longer does.
        let store = build_store(
            &repo,
            &[("lib.py", lib), ("caller.py", caller_then)],
            &unrelated_sha,
        );
        let options = DiffCheckOptions {
            head: Some(head_sha.clone()),
            ..DiffCheckOptions::default()
        };
        let report = diff_check_store(&store, &repo, &base_sha, &options).unwrap();
        assert!(!report.complete, "report: {report:?}");
        assert!(
            report
                .degraded
                .iter()
                .any(|d| d.code == "index_not_at_endpoint"),
            "degraded: {:?}",
            report.degraded
        );
        assert!(
            !report.findings.iter().any(|f| matches!(
                f.kind,
                DiffCheckFindingKind::BreakingSymbolRemoved
                    | DiffCheckFindingKind::BreakingSignatureChanged
            )),
            "a third revision's callers must not be reported as broken: {:?}",
            report.findings
        );

        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn diff_check_degrades_on_file_too_large_and_missing_index() {
        let (repo, _) = init_repo();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/a.py"), "def ok():\n    return 1\n").unwrap();
        fs::write(repo.join("src/big.py"), "def small():\n    return 1\n").unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "base"]);
        let base_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        let oversized = "#".repeat((devmap_extract::MAX_SOURCE_BYTES as usize) + 64);
        fs::write(repo.join("src/a.py"), "def ok():\n    return 2\n").unwrap();
        fs::write(repo.join("src/big.py"), &oversized).unwrap();
        run_git(&repo, &["add", "."]);
        run_git(&repo, &["commit", "-m", "head"]);
        let head_sha = run_git(&repo, &["rev-parse", "HEAD"]);

        // Index only src/big.py (leaving src/a.py missing from index) to test both degraded codes.
        let store = build_store(
            &repo,
            &[("src/big.py", "def small():\n    return 1\n")],
            &head_sha,
        );

        let report =
            diff_check_store(&store, &repo, &base_sha, &DiffCheckOptions::default()).unwrap();
        assert!(!report.complete);
        assert!(
            report.degraded.iter().any(|d| d.code == "file_too_large"),
            "expected file_too_large, got {:?}",
            report.degraded
        );
        assert!(
            report.degraded.iter().any(|d| d.code == "file_not_indexed"),
            "expected file_not_indexed, got {:?}",
            report.degraded
        );

        let _ = fs::remove_dir_all(&repo);
    }
}
