//! Generic multi-language LSP labeling pipeline for call-edge recall/precision
//! and liveness (`dead`) ground-truth datasets.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Instant;

use devmap_analyze::analyze;
use devmap_analyze::dead_tier::in_confident_branch;
use devmap_extract::languages::detect_language;
use devmap_extract::model::{ExtractedCall, Extraction, SymbolKind};
use devmap_resolve::lsp::{location_byte_in_source, LineIndex, LspAnswer, LspQuery};
use devmap_resolve::Resolver;
use rustlabel::labels::{Oracle, RecallLabel, Use};
use rustlabel::namer::Namer;
use rustlabel::run::{LocateFailure, Locator};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const SAMPLE_CAP: usize = 50;

/// One dead-code ground-truth verdict produced by querying `textDocument/references`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OracleDeadLabel {
    pub language: String,
    pub id: String,
    pub truly_dead: bool,
    pub symbol_hash: String,
    pub category: String,
    pub evidence: String,
}

/// Complete ground-truth labels file emitted by `lsplabel`, matching the exact
/// schema consumed by `real_corpus_accuracy.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OracleLabels {
    pub recall: Vec<RecallLabel>,
    pub oracle: Vec<Oracle>,
    pub dead: Vec<OracleDeadLabel>,
}

impl OracleLabels {
    pub fn encode(&self) -> Result<Vec<u8>, serde_json::Error> {
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
}

/// Runtime bounds for a single language labeling pass.
#[derive(Debug, Clone)]
pub struct OracleLimits {
    pub max_sites: usize,
    pub deadline: Instant,
    pub label_dead: bool,
    pub trace: bool,
}

impl Default for OracleLimits {
    fn default() -> Self {
        Self {
            max_sites: 500_000,
            deadline: Instant::now() + std::time::Duration::from_secs(3600),
            label_dead: true,
            trace: false,
        }
    }
}

/// Accounting report for a single language oracle run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct OracleReport {
    pub language: String,
    pub lsp_id: String,
    pub server: Option<String>,
    pub pinned_version: String,
    pub files_read: usize,
    pub sites_enumerated: usize,
    pub asked: usize,
    pub labelled: usize,
    pub external: usize,
    pub unknown: BTreeMap<String, usize>,
    pub skipped: BTreeMap<String, usize>,
    pub covered_callers: usize,
    pub uncovered_callers: usize,
    pub dead_candidates_checked: usize,
    pub dead_truly_dead: usize,
    pub dead_live: usize,
    pub dead_unknown: usize,
    pub session_failure: Option<String>,
    pub unknown_sample: Vec<String>,
}

impl OracleReport {
    pub fn balances(&self) -> bool {
        let unknown_sum: usize = self.unknown.values().sum();
        let skipped_sum: usize = self.skipped.values().sum();
        self.labelled + self.external + unknown_sum + skipped_sum == self.sites_enumerated
    }

    pub fn cut_short(&self) -> Vec<String> {
        let count = |map: &BTreeMap<String, usize>, key: &str| map.get(key).copied().unwrap_or(0);
        let mut out = Vec::new();
        if let Some(reason) = &self.session_failure {
            out.push(format!("session ended: {reason}"));
        }
        let lost = count(&self.unknown, "session_lost");
        if lost > 0 && self.session_failure.is_none() {
            out.push(format!("{lost} site(s) lost after session ended"));
        }
        let deadline = count(&self.unknown, "deadline");
        if deadline > 0 {
            out.push(format!("{deadline} site(s) past deadline"));
        }
        let over_cap = count(&self.skipped, "over_cap");
        if over_cap > 0 {
            out.push(format!("{over_cap} site(s) past -max-sites"));
        }
        out
    }
}

/// Complete output of labeling one language in a repository.
#[derive(Debug)]
pub struct OracleOutcome {
    pub labels: OracleLabels,
    pub report: OracleReport,
    pub trace: Vec<String>,
}

/// Compute the canonical `h:<12 lowercase hex>` symbol hash used in `record.json`.
pub fn symbol_hash(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    let mut hex = String::with_capacity(14);
    hex.push_str("h:");
    for b in &digest[..6] {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

/// Find the byte offset of the callee's bare identifier token within a call's
/// source span so `textDocument/definition` lands directly on the called name.
fn query_byte_for_call(source: &str, call: &ExtractedCall) -> usize {
    let bare = call
        .callee_name
        .rsplit(['.', ':', '/'])
        .next()
        .unwrap_or(&call.callee_name);
    let start = call.span.start_byte.min(source.len());
    let end = call.span.end_byte.min(source.len());
    if start < end && !bare.is_empty() {
        let slice = &source[start..end];
        if let Some(pos) = slice.rfind(bare) {
            return start + pos;
        }
    }
    start
}

/// Classify a call site construct name from the extracted call shape.
fn construct_of(language: &str, call: &ExtractedCall) -> &'static str {
    if language == "rust" {
        if let Some(recv) = &call.receiver_expr {
            if recv == "self" || recv == "Self" {
                "free_self"
            } else {
                "non_self"
            }
        } else {
            "free_self"
        }
    } else if call.receiver_expr.is_some() {
        "method_call"
    } else {
        "bare_call"
    }
}

/// Label all files of `language` using `locator` (a real `LspSession` or a
/// deterministic test double).
pub fn label_language(
    language: &str,
    lsp_id: &str,
    pinned_version: &str,
    files: &[(String, String)],
    locator: &mut dyn Locator,
    limits: &OracleLimits,
) -> OracleOutcome {
    let mut report = OracleReport {
        language: language.to_string(),
        lsp_id: lsp_id.to_string(),
        pinned_version: pinned_version.to_string(),
        files_read: files.len(),
        ..Default::default()
    };
    let mut trace = Vec::new();

    let mut extractions: Vec<Extraction> = Vec::with_capacity(files.len());
    let mut source_map: BTreeMap<&str, &str> = BTreeMap::new();
    let mut line_indices: BTreeMap<&str, LineIndex> = BTreeMap::new();
    let mut repo_callable_names: BTreeSet<String> = BTreeSet::new();
    let mut all_callers: BTreeSet<String> = BTreeSet::new();

    for (path, source) in files {
        source_map.insert(path.as_str(), source.as_str());
        line_indices.insert(path.as_str(), LineIndex::new(source));
        let ext = devmap_extract::extract_file(path, source);
        for sym in &ext.symbols {
            if matches!(
                sym.kind,
                SymbolKind::Function | SymbolKind::Method | SymbolKind::Class
            ) {
                repo_callable_names.insert(sym.name.clone());
            }
        }
        extractions.push(ext);
    }

    let namer = Namer::new(files);
    let mut recall = Vec::new();
    let mut uses_map: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut uncovered: BTreeSet<String> = BTreeSet::new();
    let mut session_dead = false;

    for ext in &extractions {
        let file = &ext.file_path;
        if detect_language(Path::new(file)) != language {
            continue;
        }
        let Some(&source) = source_map.get(file.as_str()) else {
            continue;
        };
        let Some(index) = line_indices.get(file.as_str()) else {
            continue;
        };
        for sym in &ext.symbols {
            if matches!(sym.kind, SymbolKind::Function | SymbolKind::Method) {
                all_callers.insert(sym.qualified_name.clone());
            }
        }

        for call in &ext.calls {
            report.sites_enumerated += 1;
            let caller = namer.caller_at(file, call.span.start_byte);
            all_callers.insert(caller.clone());

            let bare = call
                .callee_name
                .rsplit(['.', ':', '/'])
                .next()
                .unwrap_or(&call.callee_name);
            let query_byte = query_byte_for_call(source, call);
            let (line, character) = index.position(source, query_byte);
            let line_1based = (line + 1) as usize;

            if !repo_callable_names.contains(bare) {
                *report.skipped.entry("not_in_repo_name".into()).or_default() += 1;
                if limits.trace {
                    trace.push(format!(
                        "{file}:{line_1based} {} not_in_repo_name",
                        call.callee_name
                    ));
                }
                continue;
            }
            if session_dead {
                *report.unknown.entry("session_lost".into()).or_default() += 1;
                uncovered.insert(caller);
                continue;
            }
            if Instant::now() >= limits.deadline {
                *report.unknown.entry("deadline".into()).or_default() += 1;
                uncovered.insert(caller);
                continue;
            }
            if report.asked >= limits.max_sites {
                *report.skipped.entry("over_cap".into()).or_default() += 1;
                uncovered.insert(caller);
                continue;
            }

            report.asked += 1;

            let answer = match locator.locate(LspQuery::Definition, file, source, line, character) {
                Ok(ans) => ans,
                Err(LocateFailure::Request(msg)) => {
                    record_unknown(
                        &mut report,
                        &mut uncovered,
                        &caller,
                        file,
                        line_1based,
                        &call.callee_name,
                        "request_error",
                    );
                    if limits.trace {
                        trace.push(format!(
                            "{file}:{line_1based} {} request_error ({msg})",
                            call.callee_name
                        ));
                    }
                    continue;
                }
                Err(LocateFailure::Fatal(msg)) => {
                    session_dead = true;
                    report.session_failure = Some(msg.clone());
                    record_unknown(
                        &mut report,
                        &mut uncovered,
                        &caller,
                        file,
                        line_1based,
                        &call.callee_name,
                        "session_lost",
                    );
                    continue;
                }
            };

            if answer.locations.is_empty() {
                if answer.outside_repo > 0 && answer.undecodable == 0 {
                    report.external += 1;
                    if limits.trace {
                        trace.push(format!(
                            "{file}:{line_1based} {} external",
                            call.callee_name
                        ));
                    }
                } else if answer.undecodable > 0 {
                    record_unknown(
                        &mut report,
                        &mut uncovered,
                        &caller,
                        file,
                        line_1based,
                        &call.callee_name,
                        "undecodable",
                    );
                } else {
                    record_unknown(
                        &mut report,
                        &mut uncovered,
                        &caller,
                        file,
                        line_1based,
                        &call.callee_name,
                        "no_answer",
                    );
                }
                continue;
            }

            if answer.outside_repo > 0 {
                record_unknown(
                    &mut report,
                    &mut uncovered,
                    &caller,
                    file,
                    line_1based,
                    &call.callee_name,
                    "mixed_targets",
                );
                continue;
            }

            let mut target_ids: BTreeSet<String> = BTreeSet::new();
            for loc in &answer.locations {
                if let Some(&target_src) = source_map.get(loc.file.as_str()) {
                    let byte = location_byte_in_source(target_src, loc.line, loc.character);
                    if let Some(target) = namer.target_at(&loc.file, byte, bare) {
                        target_ids.insert(target.id);
                    } else if let Some(class_id) = namer.class_at(&loc.file, byte, bare) {
                        target_ids.insert(class_id);
                    }
                }
            }

            if target_ids.is_empty() {
                *report
                    .skipped
                    .entry("non_function_target".into())
                    .or_default() += 1;
                if limits.trace {
                    trace.push(format!(
                        "{file}:{line_1based} {} non_function_target",
                        call.callee_name
                    ));
                }
                continue;
            }

            let truth: String = target_ids.iter().cloned().collect::<Vec<_>>().join("|");
            let site = format!("{file}:{}-{}", call.span.start_byte, call.span.end_byte);
            recall.push(RecallLabel {
                language: language.to_string(),
                construct: construct_of(language, call).to_string(),
                caller: caller.clone(),
                name: call.callee_name.clone(),
                truth,
                site: Some(site),
            });
            for target_id in &target_ids {
                uses_map
                    .entry((caller.clone(), target_id.clone()))
                    .or_default();
            }
            report.labelled += 1;
            if limits.trace {
                trace.push(format!(
                    "{file}:{line_1based} {} labelled",
                    call.callee_name
                ));
            }
        }
    }

    let covered_callers: Vec<String> = all_callers.difference(&uncovered).cloned().collect();
    report.covered_callers = covered_callers.len();
    report.uncovered_callers = uncovered.len();

    let uses: Vec<Use> = uses_map
        .into_iter()
        .filter(|((caller, _), _)| !uncovered.contains(caller))
        .map(|((caller, callee), impls)| Use {
            caller,
            callee,
            impls: impls.into_iter().collect(),
        })
        .collect();

    let oracle = vec![Oracle {
        language: language.to_string(),
        covered_callers,
        uses,
    }];

    // Liveness ground-truth pass via `textDocument/references` over confident-branch
    // dead candidates produced by DevMap's analyzer.
    let mut dead = Vec::new();
    if limits.label_dead && !session_dead {
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        if let Ok(resolved) = resolver.resolve_all(&extractions) {
            let analysis = analyze(&extractions, &resolved);
            let mut decl_span_by_id: BTreeMap<String, (&str, usize)> = BTreeMap::new();
            for ext in &extractions {
                for sym in &ext.symbols {
                    decl_span_by_id.insert(
                        sym.qualified_name.clone(),
                        (ext.file_path.as_str(), sym.span.start_byte),
                    );
                }
            }

            for row in &analysis.dead_symbols {
                if row.is_exempt {
                    continue;
                }
                if detect_language(Path::new(&row.file_path)) != language {
                    continue;
                }
                if !in_confident_branch(f64::from(row.confidence), row.exemption_reason.as_deref())
                {
                    continue;
                }
                let id = format!("{}::{}", row.file_path, row.symbol_name);
                let Some(&(file, start_byte)) = decl_span_by_id
                    .get(&row.symbol_name)
                    .or_else(|| decl_span_by_id.get(&id))
                else {
                    report.dead_unknown += 1;
                    continue;
                };
                let Some(&source) = source_map.get(file) else {
                    report.dead_unknown += 1;
                    continue;
                };
                let Some(index) = line_indices.get(file) else {
                    report.dead_unknown += 1;
                    continue;
                };
                let bare = row
                    .symbol_name
                    .rsplit(['.', ':', '/'])
                    .next()
                    .unwrap_or(&row.symbol_name);
                let search_end = (start_byte + 160).min(source.len());
                let name_byte = source[start_byte..search_end]
                    .find(bare)
                    .map_or(start_byte, |offset| start_byte + offset);
                let (line, character) = index.position(source, name_byte);
                report.dead_candidates_checked += 1;

                match locator.locate(LspQuery::References, file, source, line, character) {
                    Ok(LspAnswer {
                        locations,
                        undecodable: 0,
                        ..
                    }) => {
                        let has_external_ref = locations.iter().any(|loc| {
                            !(loc.file == file && loc.line == line && loc.character == character)
                        });
                        let truly_dead = !has_external_ref;
                        if truly_dead {
                            report.dead_truly_dead += 1;
                        } else {
                            report.dead_live += 1;
                        }
                        let category = if truly_dead {
                            "rg_declaration_only"
                        } else {
                            "direct_reference"
                        };
                        let evidence = if truly_dead {
                            "LSP textDocument/references returned 0 non-declaration references"
                                .to_string()
                        } else {
                            format!(
                                "LSP textDocument/references returned {} reference(s)",
                                locations.len()
                            )
                        };
                        dead.push(OracleDeadLabel {
                            language: language.to_string(),
                            id: id.clone(),
                            truly_dead,
                            symbol_hash: symbol_hash(&id),
                            category: category.to_string(),
                            evidence,
                        });
                    }
                    Ok(_) | Err(LocateFailure::Request(_)) => {
                        report.dead_unknown += 1;
                    }
                    Err(LocateFailure::Fatal(msg)) => {
                        report.session_failure = Some(msg);
                        report.dead_unknown += 1;
                        break;
                    }
                }
            }
        }
    }

    OracleOutcome {
        labels: OracleLabels {
            recall,
            oracle,
            dead,
        },
        report,
        trace,
    }
}

fn record_unknown(
    report: &mut OracleReport,
    uncovered: &mut BTreeSet<String>,
    caller: &str,
    file: &str,
    line: usize,
    name: &str,
    reason: &str,
) {
    *report.unknown.entry(reason.to_string()).or_default() += 1;
    uncovered.insert(caller.to_string());
    if report.unknown_sample.len() < SAMPLE_CAP {
        report
            .unknown_sample
            .push(format!("{file}:{line} {name} {reason}"));
    }
}
