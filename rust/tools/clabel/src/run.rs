//! Pure label synthesis for C: maps Clang AST bindings to DevMap symbol IDs
//! using `rustlabel::namer::Namer` and buckets every enumerated site into a
//! balanced [`Report`].

use std::collections::{BTreeMap, BTreeSet};

use rustlabel::labels::{Labels, Oracle, RecallLabel, Use};
use rustlabel::namer::Namer;
use serde::{Deserialize, Serialize};

const LANGUAGE: &str = "c";
const SAMPLE_CAP: usize = 50;

/// One resolved (or unresolved) site emitted by the Clang AST walker.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct SiteRecord {
    /// Relative path of the file containing the site.
    pub file: String,
    /// Byte offset of the site's name token.
    pub at: usize,
    /// Byte span `[start, end)` of the enclosing call expression, when `is_call`.
    #[serde(default)]
    pub span: Option<[usize; 2]>,
    /// Function name spelled at the site.
    pub name: String,
    /// `direct` for a direct function call, `value` for a function reference.
    pub construct: String,
    /// `bound`, `external`, `unknown`, or `skip`.
    pub outcome: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub target: Option<TargetRecord>,
}

/// Declaration location of a target function in the repository.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TargetRecord {
    pub file: String,
    pub at: usize,
    pub name: String,
}

/// Per-file summary from the Clang AST pass.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct FileRecord {
    pub file: String,
    #[serde(default)]
    pub cut: Option<String>,
    #[serde(default)]
    pub clang_failed: Option<String>,
    #[serde(default)]
    pub sites: Vec<SiteRecord>,
}

/// Balanced accounting report for a `clabel` run.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub clang: Option<String>,
    pub compile_commands: Option<String>,
    pub files_read: usize,
    pub translation_units_parsed: usize,
    pub translation_units_failed: usize,
    pub files_cut: usize,
    pub sites_enumerated: usize,
    pub labelled: usize,
    pub external: usize,
    pub unknown: BTreeMap<String, usize>,
    pub skipped: BTreeMap<String, usize>,
    pub recall_rows: usize,
    pub recall_rows_collapsed: usize,
    pub covered_callers: usize,
    pub uncovered_callers: usize,
    pub failed_tu_sample: Vec<String>,
    pub unknown_sample: Vec<String>,
}

impl Report {
    pub fn cut_short(&self) -> Vec<String> {
        let mut why = Vec::new();
        if self.files_cut > 0 {
            why.push(format!(
                "{} file(s) were not labelled: the run's deadline passed",
                self.files_cut
            ));
        }
        let over_cap = self.skipped.get("over_cap").copied().unwrap_or(0);
        if over_cap > 0 {
            why.push(format!(
                "{over_cap} site(s) were not asked: -max-sites stopped the run"
            ));
        }
        why
    }

    pub fn balances(&self) -> bool {
        self.labelled
            + self.external
            + self.unknown.values().sum::<usize>()
            + self.skipped.values().sum::<usize>()
            == self.sites_enumerated
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub labels: Labels,
    pub report: Report,
    pub trace: Vec<String>,
}

fn line_number(source: &str, byte: usize) -> usize {
    let end = byte.min(source.len());
    source.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

/// Convert parsed Clang TU records and repository C sources into DevMap labels.
pub fn build_labels(
    sources: &[(String, String)],
    file_records: &[FileRecord],
    clang_version: Option<String>,
    compile_commands: Option<String>,
    trace_enabled: bool,
) -> Outcome {
    let namer = Namer::new(sources);
    let source_by_file: BTreeMap<&str, &str> = sources
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    let mut report = Report {
        clang: clang_version,
        compile_commands,
        files_read: sources.len(),
        ..Report::default()
    };

    let mut uncovered: BTreeSet<String> = BTreeSet::new();
    let mut recall_rows: Vec<RecallLabel> = Vec::new();
    let mut seen_sites: BTreeSet<(String, String, String, Option<String>)> = BTreeSet::new();
    let mut oracle_uses: BTreeSet<(String, String)> = BTreeSet::new();
    let mut trace: Vec<String> = Vec::new();

    let mut parsed_files: BTreeSet<&str> = BTreeSet::new();

    for rec in file_records {
        if rec.cut.is_some() {
            report.files_cut += 1;
            uncovered.insert(rec.file.clone());
            for c in namer.callers_in(&rec.file) {
                uncovered.insert(c.to_string());
            }
            continue;
        }
        if let Some(err) = &rec.clang_failed {
            report.translation_units_failed += 1;
            if report.failed_tu_sample.len() < SAMPLE_CAP {
                report.failed_tu_sample.push(format!("{}: {err}", rec.file));
            }
            uncovered.insert(rec.file.clone());
            for c in namer.callers_in(&rec.file) {
                uncovered.insert(c.to_string());
            }
            continue;
        }
        parsed_files.insert(rec.file.as_str());
        report.translation_units_parsed += 1;

        for site in &rec.sites {
            report.sites_enumerated += 1;
            let caller = namer.caller_at(&site.file, site.at);
            let line = source_by_file
                .get(site.file.as_str())
                .map_or(0, |s| line_number(s, site.at));

            match site.outcome.as_str() {
                "bound" => {
                    let target = site
                        .target
                        .as_ref()
                        .and_then(|t| namer.target_at(&t.file, t.at, &t.name));
                    match target {
                        Some(t) => {
                            report.labelled += 1;
                            let site_str = site
                                .span
                                .map(|[s, e]| format!("{}:{s}-{e}", site.file))
                                .or_else(|| {
                                    Some(format!(
                                        "{}:{}-{}",
                                        site.file,
                                        site.at,
                                        site.at + site.name.len()
                                    ))
                                });
                            oracle_uses.insert((caller.clone(), t.id.clone()));
                            let key = (
                                caller.clone(),
                                site.name.clone(),
                                t.id.clone(),
                                site_str.clone(),
                            );
                            if seen_sites.insert(key) {
                                recall_rows.push(RecallLabel {
                                    language: LANGUAGE.to_string(),
                                    construct: site.construct.clone(),
                                    caller: caller.clone(),
                                    name: site.name.clone(),
                                    truth: t.id.clone(),
                                    site: site_str,
                                });
                            } else {
                                report.recall_rows_collapsed += 1;
                            }
                            if trace_enabled {
                                trace.push(format!(
                                    "{}:{line} {} {} bound -> {}",
                                    site.file, site.name, site.construct, t.id
                                ));
                            }
                        }
                        None => {
                            *report
                                .unknown
                                .entry("target_unnamed".to_string())
                                .or_default() += 1;
                            uncovered.insert(caller.clone());
                            if report.unknown_sample.len() < SAMPLE_CAP {
                                report.unknown_sample.push(format!(
                                    "{}:{line} {} target_unnamed",
                                    site.file, site.name
                                ));
                            }
                            if trace_enabled {
                                trace.push(format!(
                                    "{}:{line} {} {} unknown(target_unnamed)",
                                    site.file, site.name, site.construct
                                ));
                            }
                        }
                    }
                }
                "external" => {
                    report.external += 1;
                    if trace_enabled {
                        trace.push(format!(
                            "{}:{line} {} {} external",
                            site.file, site.name, site.construct
                        ));
                    }
                }
                "skip" => {
                    let reason = site.reason.clone().unwrap_or_else(|| "skipped".to_string());
                    *report.skipped.entry(reason.clone()).or_default() += 1;
                    if trace_enabled {
                        trace.push(format!(
                            "{}:{line} {} {} skip({reason})",
                            site.file, site.name, site.construct
                        ));
                    }
                }
                _ => {
                    let reason = site.reason.clone().unwrap_or_else(|| "unknown".to_string());
                    *report.unknown.entry(reason.clone()).or_default() += 1;
                    uncovered.insert(caller.clone());
                    if report.unknown_sample.len() < SAMPLE_CAP {
                        report
                            .unknown_sample
                            .push(format!("{}:{line} {} {reason}", site.file, site.name));
                    }
                    if trace_enabled {
                        trace.push(format!(
                            "{}:{line} {} {} unknown({reason})",
                            site.file, site.name, site.construct
                        ));
                    }
                }
            }
        }
    }

    // Any source file that was never part of any parsed TU stays uncovered.
    for (file, _) in sources {
        if !parsed_files.contains(file.as_str()) {
            uncovered.insert(file.clone());
            for c in namer.callers_in(file) {
                uncovered.insert(c.to_string());
            }
        }
    }

    recall_rows.sort_by(|a, b| {
        a.caller
            .cmp(&b.caller)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.truth.cmp(&b.truth))
            .then_with(|| a.site.cmp(&b.site))
    });
    report.recall_rows = recall_rows.len();

    let mut covered_callers: Vec<String> = Vec::new();
    for caller in namer.callers() {
        if uncovered.contains(caller) {
            report.uncovered_callers += 1;
        } else {
            covered_callers.push(caller.to_string());
        }
    }
    covered_callers.sort();
    covered_callers.dedup();
    report.covered_callers = covered_callers.len();

    let uses: Vec<Use> = oracle_uses
        .into_iter()
        .filter(|(caller, _)| !uncovered.contains(caller))
        .map(|(caller, callee)| Use {
            caller,
            callee,
            impls: Vec::new(),
        })
        .collect();

    let labels = Labels {
        recall: recall_rows,
        oracle: vec![Oracle {
            language: LANGUAGE.to_string(),
            covered_callers,
            uses,
        }],
        dead: Vec::new(),
    };

    Outcome {
        labels,
        report,
        trace,
    }
}
