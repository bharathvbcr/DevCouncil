//! Pure label synthesis for Java: maps `javac` semantic bindings to DevMap
//! symbol IDs through `rustlabel::namer::Namer` and produces a balanced
//! [`Report`].

use std::collections::{BTreeMap, BTreeSet};

use rustlabel::labels::{Labels, Oracle, RecallLabel, Use};
use rustlabel::namer::Namer;
use serde::{Deserialize, Serialize};

const LANGUAGE: &str = "java";
const SAMPLE_CAP: usize = 50;

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Start(Start),
    File(FileRecord),
    Done(Done),
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Start {
    pub javac: String,
    #[serde(default)]
    pub files: usize,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FileRecord {
    pub file: String,
    #[serde(default)]
    pub unread: Option<String>,
    #[serde(default)]
    pub sites: Vec<SiteRecord>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SiteRecord {
    pub at: usize,
    #[serde(default)]
    pub span: Option<[usize; 2]>,
    pub name: String,
    pub construct: String,
    pub outcome: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub target: Option<TargetRecord>,
    #[serde(default)]
    pub impls: Vec<TargetRecord>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TargetRecord {
    pub file: String,
    pub at: usize,
    pub name: String,
    /// `method` or `class` (for implicit default constructors).
    #[serde(default = "default_like")]
    pub like: String,
}

fn default_like() -> String {
    "method".to_string()
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Done {
    #[serde(default)]
    pub cut: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub javac: Option<String>,
    pub files_read: usize,
    pub files_unread: usize,
    pub files_missing: usize,
    pub sites_enumerated: usize,
    pub labelled: usize,
    pub external: usize,
    pub unknown: BTreeMap<String, usize>,
    pub skipped: BTreeMap<String, usize>,
    pub impls_unnamed: usize,
    pub recall_rows: usize,
    pub recall_rows_collapsed: usize,
    pub covered_callers: usize,
    pub uncovered_callers: usize,
    pub shim_failure: Option<String>,
    pub unknown_sample: Vec<String>,
}

impl Report {
    pub fn cut_short(&self) -> Vec<String> {
        let mut why = Vec::new();
        let over_cap = self.skipped.get("over_cap").copied().unwrap_or(0);
        if over_cap > 0 {
            why.push(format!(
                "{over_cap} site(s) were not asked: -max-sites stopped the run"
            ));
        }
        if self.files_missing > 0 {
            why.push(format!(
                "the javac shim stopped before reporting {} file(s){}",
                self.files_missing,
                self.shim_failure
                    .as_ref()
                    .map(|f| format!(" ({f})"))
                    .unwrap_or_default()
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

#[derive(Debug, Clone, Default)]
pub struct ShimOutput {
    pub start: Option<Start>,
    pub files: BTreeMap<String, FileRecord>,
    pub done: Option<Done>,
    pub failure: Option<String>,
}

fn line_number(source: &str, byte: usize) -> usize {
    let end = byte.min(source.len());
    source.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

fn resolve_target(namer: &Namer, t: &TargetRecord) -> Option<String> {
    if t.like == "class" {
        namer
            .class_at(&t.file, t.at, &t.name)
            .or_else(|| namer.target_at(&t.file, t.at, &t.name).map(|x| x.id))
    } else {
        namer
            .target_at(&t.file, t.at, &t.name)
            .map(|x| x.id)
            .or_else(|| namer.class_at(&t.file, t.at, &t.name))
    }
}

/// Convert `javac` shim output and repository Java sources into DevMap labels.
pub fn build_labels(
    sources: &[(String, String)],
    shim: &ShimOutput,
    max_sites: usize,
    trace_enabled: bool,
) -> Outcome {
    let namer = Namer::new(sources);
    let source_by_file: BTreeMap<&str, &str> = sources
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();

    let mut report = Report {
        javac: shim.start.as_ref().map(|s| s.javac.clone()),
        files_read: sources.len(),
        shim_failure: shim.failure.clone(),
        ..Report::default()
    };

    let mut uncovered: BTreeSet<String> = BTreeSet::new();
    let mut recall_rows: Vec<RecallLabel> = Vec::new();
    let mut seen_sites: BTreeSet<(String, String, String, Option<String>)> = BTreeSet::new();
    let mut oracle_uses: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    let mut trace: Vec<String> = Vec::new();
    let mut total_sites = 0usize;

    for (file, _) in sources {
        let Some(rec) = shim.files.get(file) else {
            report.files_missing += 1;
            uncovered.insert(file.clone());
            for c in namer.callers_in(file) {
                uncovered.insert(c.to_string());
            }
            continue;
        };
        if rec.unread.is_some() {
            report.files_unread += 1;
            uncovered.insert(file.clone());
            for c in namer.callers_in(file) {
                uncovered.insert(c.to_string());
            }
            continue;
        }

        for site in &rec.sites {
            report.sites_enumerated += 1;
            let caller = namer.caller_at(file, site.at);
            let line = source_by_file
                .get(file.as_str())
                .map_or(0, |s| line_number(s, site.at));

            if total_sites >= max_sites {
                *report.skipped.entry("over_cap".to_string()).or_default() += 1;
                uncovered.insert(caller);
                continue;
            }
            total_sites += 1;

            match site.outcome.as_str() {
                "bound" => {
                    let target_id = site.target.as_ref().and_then(|t| resolve_target(&namer, t));
                    match target_id {
                        Some(id) => {
                            report.labelled += 1;
                            let mut impl_ids: BTreeSet<String> = BTreeSet::new();
                            for imp in &site.impls {
                                match resolve_target(&namer, imp) {
                                    Some(imp_id) if imp_id != id => {
                                        impl_ids.insert(imp_id);
                                    }
                                    Some(_) => {}
                                    None => {
                                        report.impls_unnamed += 1;
                                    }
                                }
                            }
                            let mut truth_parts = vec![id.clone()];
                            truth_parts.extend(impl_ids.iter().cloned());
                            let truth = truth_parts.join("|");

                            oracle_uses
                                .entry((caller.clone(), id.clone()))
                                .or_default()
                                .extend(impl_ids);

                            let site_str = site
                                .span
                                .map(|[s, e]| format!("{file}:{s}-{e}"))
                                .or_else(|| {
                                    Some(format!(
                                        "{file}:{}-{}",
                                        site.at,
                                        site.at + site.name.len()
                                    ))
                                });
                            let key = (
                                caller.clone(),
                                site.name.clone(),
                                truth.clone(),
                                site_str.clone(),
                            );
                            if seen_sites.insert(key) {
                                recall_rows.push(RecallLabel {
                                    language: LANGUAGE.to_string(),
                                    construct: site.construct.clone(),
                                    caller: caller.clone(),
                                    name: site.name.clone(),
                                    truth: truth.clone(),
                                    site: site_str,
                                });
                            } else {
                                report.recall_rows_collapsed += 1;
                            }
                            if trace_enabled {
                                trace.push(format!(
                                    "{file}:{line} {} {} bound -> {truth}",
                                    site.name, site.construct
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
                                report
                                    .unknown_sample
                                    .push(format!("{file}:{line} {} target_unnamed", site.name));
                            }
                            if trace_enabled {
                                trace.push(format!(
                                    "{file}:{line} {} {} unknown(target_unnamed)",
                                    site.name, site.construct
                                ));
                            }
                        }
                    }
                }
                "external" => {
                    report.external += 1;
                    if trace_enabled {
                        trace.push(format!(
                            "{file}:{line} {} {} external",
                            site.name, site.construct
                        ));
                    }
                }
                "skip" => {
                    let reason = site.reason.clone().unwrap_or_else(|| "skipped".to_string());
                    *report.skipped.entry(reason.clone()).or_default() += 1;
                    if trace_enabled {
                        trace.push(format!(
                            "{file}:{line} {} {} skip({reason})",
                            site.name, site.construct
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
                            .push(format!("{file}:{line} {} {reason}", site.name));
                    }
                    if trace_enabled {
                        trace.push(format!(
                            "{file}:{line} {} {} unknown({reason})",
                            site.name, site.construct
                        ));
                    }
                }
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
        .filter(|((caller, _), _)| !uncovered.contains(caller))
        .map(|((caller, callee), impls)| Use {
            caller,
            callee,
            impls: impls.into_iter().collect(),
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
