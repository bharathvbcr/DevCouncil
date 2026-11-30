//! From the shim's bindings to labels. Nothing is dropped silently: every call
//! or value site the shim enumerated lands in exactly one bucket of the
//! [`Report`] (`labelled + external + unknown + skipped = sites_enumerated`),
//! and a caller with any site that is unknown is left out of the oracle's
//! covered callers.
//!
//! This is pure: it takes the shim's records and the checkout's sources, so a
//! test can script any binding without node.

use std::collections::{BTreeMap, BTreeSet};

use rustlabel::labels::{Labels, Oracle, RecallLabel, Use};
use rustlabel::namer::Namer;
use serde::{Deserialize, Serialize};

const LANGUAGE: &str = "typescript";

/// How many unknown sites a report names. Counts are never capped.
const SAMPLE_CAP: usize = 50;

/// One line of the shim's output.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Record {
    Start(Start),
    File(FileRecord),
    Done(Done),
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Project {
    pub config: String,
    pub files: usize,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Start {
    pub typescript: String,
    #[serde(default)]
    pub projects: Vec<Project>,
}

/// What the shim did with one file DevMap indexes.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct FileRecord {
    pub file: String,
    /// Not labelled: the run's deadline had passed.
    #[serde(default)]
    pub cut: Option<String>,
    /// Not labelled: no program loaded the file.
    #[serde(default)]
    pub unread: Option<String>,
    /// Not labelled: the parser recovered from errors, so its tree may not be
    /// the code.
    #[serde(default)]
    pub syntax_errors: usize,
    /// Calls with no name to bind (`f()()`, `handlers[k]()`).
    #[serde(default)]
    pub unsupported_callees: Vec<Unsupported>,
    #[serde(default)]
    pub sites: Vec<SiteRecord>,
}

/// A call with no name to bind: where it is, and the body that holds it.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Unsupported {
    pub at: usize,
    #[serde(default)]
    pub scope: Option<usize>,
}

/// One site: where its name is, how it is written, and what the checker said.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SiteRecord {
    /// Byte offset of the name token.
    pub at: usize,
    /// Byte offset of the start of the innermost function body holding the
    /// site, or `None` at module level. The caller is the DevMap callable
    /// around it, which is how DevMap's extractor attributes a call.
    #[serde(default)]
    pub scope: Option<usize>,
    pub name: String,
    /// `call`, `value` (a function named without being called) or `use` (an
    /// `export { f }`: a use the oracle records, never a recall site).
    pub kind: String,
    pub construct: String,
    /// `bound`, `external`, `unknown` or `skip`.
    pub outcome: String,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub targets: Vec<TargetRecord>,
    #[serde(default)]
    pub impls: Vec<TargetRecord>,
}

/// A declaration the checker bound a site to: the start of its name token.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TargetRecord {
    pub file: String,
    pub at: usize,
    pub name: String,
    /// `function`, `dispatch` (an interface or abstract method), `class`,
    /// `variable` (a binding whose value is no function the checker can show)
    /// or `wrapped` (a binding to a call's result, `memo(C)`).
    pub like: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Done {
    #[serde(default)]
    pub cut: Option<String>,
    #[serde(default)]
    pub unresolved_relative_imports: usize,
    #[serde(default)]
    pub unresolved_relative_sample: Vec<String>,
}

/// What a run did, in counts that add up: `sites_enumerated` is `labelled +
/// external + sum(unknown) + sum(skipped)`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub typescript: Option<String>,
    pub projects: Vec<Project>,
    /// TypeScript and JavaScript files DevMap indexes in the checkout.
    pub files_read: usize,
    pub files_with_syntax_errors: usize,
    /// Files no program loaded.
    pub files_unread: usize,
    /// Files not labelled because the deadline passed.
    pub files_cut: usize,
    /// Files the shim never reported: it stopped early.
    pub files_missing: usize,
    /// Call and value sites in the files labelled.
    pub sites_enumerated: usize,
    /// Sites that became a `recall` label.
    pub labelled: usize,
    /// Bound outside the checkout: no label, and no reason to distrust the
    /// caller.
    pub external: usize,
    /// Sites no label could be made for, by reason: `no_symbol`,
    /// `no_declaration`, `unresolved_import`, `mixed_targets`,
    /// `alias_unanswered`, `wrapped_value`, `target_unnamed`.
    pub unknown: BTreeMap<String, usize>,
    /// Sites deliberately not labelled, by reason: `not_in_repo_name`,
    /// `non_function_target`, `over_cap`.
    pub skipped: BTreeMap<String, usize>,
    /// Calls with no name to bind; their callers are not covered.
    pub unsupported_callees: usize,
    /// `export { f }` and `export default f`: uses the oracle records, not
    /// recall sites.
    pub export_uses: usize,
    /// Implementations the checker found that DevMap has no callable for. They
    /// cannot be the target of a DevMap edge, so they are left out of `truth`.
    pub impls_unnamed: usize,
    /// Recall rows written, one per site (`site` is `file:line:col`): two
    /// calls of one function from one caller are two rows, as golabel writes
    /// them, so recall is weighted per site.
    pub recall_rows: usize,
    /// Rows dropped because they repeat a (caller, name, truth) at one site.
    pub recall_rows_collapsed: usize,
    pub covered_callers: usize,
    pub uncovered_callers: usize,
    /// In-checkout imports (relative, a `paths` alias, a checkout package)
    /// that do not resolve: every name they bring is unknown.
    pub unresolved_relative_imports: usize,
    pub unresolved_relative_sample: Vec<String>,
    /// Why the shim stopped early, when it did.
    pub shim_failure: Option<String>,
    /// Up to 50 unknown sites, `file:line name reason`.
    pub unknown_sample: Vec<String>,
}

impl Report {
    /// Why the run did not label every file it meant to: the deadline passed,
    /// `-max-sites` was reached, or the shim stopped. Empty for a complete run.
    ///
    /// Sites the checker could not answer are not here: they are limits of the
    /// oracle, and every real corpus has some. A cut-short run is different:
    /// its labels cover only part of the checkout, which the labels file
    /// cannot show, so the binary exits non-zero.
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
        if self.files_missing > 0 {
            why.push(format!(
                "the shim stopped before reporting {} file(s){}",
                self.files_missing,
                self.shim_failure
                    .as_ref()
                    .map(|f| format!(" ({f})"))
                    .unwrap_or_default()
            ));
        }
        why
    }

    /// Whether every enumerated site is in exactly one bucket.
    pub fn balances(&self) -> bool {
        self.labelled
            + self.external
            + self.unknown.values().sum::<usize>()
            + self.skipped.values().sum::<usize>()
            == self.sites_enumerated
    }
}

/// The labels and the account of how they were made.
#[derive(Debug, Clone)]
pub struct Outcome {
    pub labels: Labels,
    pub report: Report,
    /// One `file:line name construct outcome` per site, when asked for.
    pub trace: Vec<String>,
    /// The caller every site in a labelled file was attributed to, for review
    /// and for the test that holds it equal to DevMap's own attribution.
    pub site_callers: Vec<SiteCaller>,
}

/// Where a site is and the caller it was attributed to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteCaller {
    pub file: String,
    pub at: usize,
    pub name: String,
    pub caller: String,
}

/// The shim's output, parsed.
#[derive(Debug, Clone, Default)]
pub struct ShimOutput {
    pub start: Option<Start>,
    pub files: BTreeMap<String, FileRecord>,
    pub done: Option<Done>,
    /// Set when the shim exited non-zero after it started.
    pub failure: Option<String>,
}

impl ShimOutput {
    /// Parse JSON lines. A line that is not a record is an error: the shim
    /// and this host are one tool, and a line neither understands is a bug.
    pub fn parse(stdout: &str) -> Result<Self, String> {
        let mut out = ShimOutput::default();
        for (i, line) in stdout.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            let record: Record = serde_json::from_str(line).map_err(|e| {
                let shown: String = line.chars().take(200).collect();
                format!("shim output line {}: {e}: {shown}", i + 1)
            })?;
            match record {
                Record::Start(s) => out.start = Some(s),
                Record::File(f) => {
                    let name = f.file.clone();
                    if out.files.insert(name.clone(), f).is_some() {
                        return Err(format!("the shim reported {name} twice"));
                    }
                }
                Record::Done(d) => out.done = Some(d),
            }
        }
        Ok(out)
    }
}

/// Whether DevMap scores a file as TypeScript (`language_of` in the runner:
/// TSX, JavaScript and JSX count as TypeScript there).
pub fn is_typescript_family(path: &str) -> bool {
    matches!(
        devmap_extract::languages::detect_language(std::path::Path::new(path)),
        "typescript" | "tsx" | "javascript" | "jsx"
    )
}

struct Run<'a> {
    sources: BTreeMap<&'a str, &'a str>,
    namer: &'a Namer,
    report: Report,
    uncovered: BTreeSet<String>,
    recall: Vec<RecallLabel>,
    uses: BTreeMap<(String, String), BTreeSet<String>>,
    trace: Option<Vec<String>>,
    site_callers: Vec<SiteCaller>,
}

/// Label `files` (`(path, source)` pairs, DevMap's relative paths, the
/// TypeScript-family files of the checkout) from the shim's bindings.
pub fn label(files: &[(String, String)], namer: &Namer, shim: &ShimOutput, trace: bool) -> Outcome {
    let mut run = Run {
        sources: files
            .iter()
            .map(|(p, s)| (p.as_str(), s.as_str()))
            .collect(),
        namer,
        report: Report {
            files_read: files.len(),
            typescript: shim.start.as_ref().map(|s| s.typescript.clone()),
            projects: shim
                .start
                .as_ref()
                .map(|s| s.projects.clone())
                .unwrap_or_default(),
            shim_failure: shim.failure.clone(),
            ..Report::default()
        },
        uncovered: BTreeSet::new(),
        recall: Vec::new(),
        uses: BTreeMap::new(),
        trace: trace.then(Vec::new),
        site_callers: Vec::new(),
    };
    if let Some(done) = &shim.done {
        run.report.unresolved_relative_imports = done.unresolved_relative_imports;
        run.report.unresolved_relative_sample = done.unresolved_relative_sample.clone();
    }
    let paths: Vec<&str> = run.sources.keys().copied().collect();
    for path in paths {
        match shim.files.get(path) {
            None => {
                run.report.files_missing += 1;
                run.uncover_file(path);
            }
            Some(f) if f.cut.is_some() => {
                run.report.files_cut += 1;
                run.uncover_file(path);
            }
            Some(f) if f.unread.is_some() => {
                run.report.files_unread += 1;
                run.uncover_file(path);
            }
            Some(f) if f.syntax_errors > 0 => {
                run.report.files_with_syntax_errors += 1;
                run.uncover_file(path);
            }
            Some(f) => run.label_file(path, f),
        }
    }
    run.finish()
}

impl Run<'_> {
    fn uncover_file(&mut self, path: &str) {
        self.uncovered.insert(path.to_string());
        for id in self.namer.callers_in(path) {
            self.uncovered.insert(id.to_string());
        }
    }

    /// The DevMap callable whose span holds `scope`, the start of the body a
    /// site is written in; the file for a site at module level.
    fn caller(&self, file: &str, scope: Option<usize>) -> String {
        scope.map_or_else(|| file.to_string(), |s| self.namer.caller_at(file, s))
    }

    fn line_of(&self, file: &str, byte: usize) -> usize {
        self.position_of(file, byte).0
    }

    /// The 1-based line and byte column of `byte` in `file`.
    fn position_of(&self, file: &str, byte: usize) -> (usize, usize) {
        self.sources.get(file).map_or((0, 0), |s| {
            let before = &s.as_bytes()[..byte.min(s.len())];
            let line = before.iter().filter(|b| **b == b'\n').count() + 1;
            let col = before.len()
                - before
                    .iter()
                    .rposition(|b| *b == b'\n')
                    .map_or(0, |i| i + 1)
                + 1;
            (line, col)
        })
    }

    fn note(&mut self, file: &str, site: &SiteRecord, what: &str) {
        if self.trace.is_some() {
            let line = format!(
                "{file}:{} {} {} {what}",
                self.line_of(file, site.at),
                site.name,
                site.construct
            );
            if let Some(trace) = self.trace.as_mut() {
                trace.push(line);
            }
        }
    }

    fn unknown(&mut self, file: &str, site: &SiteRecord, caller: &str, reason: &str) {
        *self.report.unknown.entry(reason.to_string()).or_default() += 1;
        self.uncovered.insert(caller.to_string());
        if self.report.unknown_sample.len() < SAMPLE_CAP {
            let line = self.line_of(file, site.at);
            self.report
                .unknown_sample
                .push(format!("{file}:{line} {} {reason}", site.name));
        }
        self.note(file, site, &format!("unknown:{reason}"));
    }

    fn label_file(&mut self, file: &str, record: &FileRecord) {
        for u in &record.unsupported_callees {
            self.report.unsupported_callees += 1;
            let caller = self.caller(file, u.scope);
            self.uncovered.insert(caller);
        }
        for site in &record.sites {
            let caller = self.caller(file, site.scope);
            self.site_callers.push(SiteCaller {
                file: file.to_string(),
                at: site.at,
                name: site.name.clone(),
                caller: caller.clone(),
            });
            let is_use = site.kind == "use";
            if is_use {
                if site.outcome == "bound" {
                    if let Some((truth, _)) = self.name_targets(site) {
                        self.report.export_uses += 1;
                        self.add_use(&caller, &truth);
                    }
                }
                continue;
            }
            self.report.sites_enumerated += 1;
            match site.outcome.as_str() {
                "external" => {
                    self.report.external += 1;
                    self.note(file, site, "external");
                }
                "skip" => {
                    let reason = site.reason.as_deref().unwrap_or("unspecified");
                    *self.report.skipped.entry(reason.to_string()).or_default() += 1;
                    self.note(file, site, &format!("skip:{reason}"));
                }
                "unknown" if site.reason.as_deref() == Some("over_cap") => {
                    *self
                        .report
                        .skipped
                        .entry("over_cap".to_string())
                        .or_default() += 1;
                    self.uncovered.insert(caller.clone());
                    self.note(file, site, "skip:over_cap");
                }
                "unknown" => {
                    let reason = site.reason.clone().unwrap_or_else(|| "unspecified".into());
                    self.unknown(file, site, &caller, &reason);
                }
                "bound" => match self.name_targets(site) {
                    Some((truth, _)) => {
                        self.report.labelled += 1;
                        self.note(file, site, &format!("label {}", truth.join("|")));
                        self.add_use(&caller, &truth);
                        let (line, col) = self.position_of(file, site.at);
                        self.recall.push(RecallLabel {
                            language: LANGUAGE.to_string(),
                            construct: site.construct.clone(),
                            caller: caller.clone(),
                            name: site.name.clone(),
                            truth: truth.join("|"),
                            site: Some(format!("{file}:{line}:{col}")),
                        });
                    }
                    None => {
                        let mut reason = self.unnamed_reason(site);
                        // A wrapper's result named as a value (`value={memoized}`)
                        // calls nothing at the site: when DevMap holds no
                        // callable for it, no DevMap edge can be its use.
                        if site.kind == "value" && reason == "wrapped_value" {
                            reason = "non_function_target";
                        }
                        if reason == "non_function_target" {
                            *self.report.skipped.entry(reason.to_string()).or_default() += 1;
                            self.note(file, site, "skip:non_function_target");
                        } else {
                            self.unknown(file, site, &caller, reason);
                        }
                    }
                },
                other => {
                    let reason = format!("shim_outcome_{other}");
                    self.unknown(file, site, &caller, &reason);
                }
            }
        }
    }

    /// DevMap's ids for a bound site: its targets in order, then its
    /// implementations, sorted. `None` when a target has no DevMap callable.
    fn name_targets(&mut self, site: &SiteRecord) -> Option<(Vec<String>, usize)> {
        let mut truth: Vec<String> = Vec::new();
        for t in &site.targets {
            let id = match t.like.as_str() {
                "class" => self.namer.class_at(&t.file, t.at, &t.name),
                _ => self.namer.target_at(&t.file, t.at, &t.name).map(|x| x.id),
            }?;
            if !truth.contains(&id) {
                truth.push(id);
            }
        }
        if truth.is_empty() {
            return None;
        }
        let mut impls = BTreeSet::new();
        let mut unnamed = 0;
        for i in &site.impls {
            match self.namer.target_at(&i.file, i.at, &i.name) {
                Some(t) => {
                    impls.insert(t.id);
                }
                None => unnamed += 1,
            }
        }
        self.report.impls_unnamed += unnamed;
        for id in impls {
            if !truth.contains(&id) {
                truth.push(id);
            }
        }
        Some((truth, unnamed))
    }

    /// Why a bound site has no DevMap name: a binding whose value is no
    /// function is skipped; a wrapper's result is unanswerable; a function
    /// DevMap did not extract is unknown.
    fn unnamed_reason(&self, site: &SiteRecord) -> &'static str {
        let unnamed: Vec<&TargetRecord> = site
            .targets
            .iter()
            .filter(|t| match t.like.as_str() {
                "class" => self.namer.class_at(&t.file, t.at, &t.name).is_none(),
                _ => self.namer.target_at(&t.file, t.at, &t.name).is_none(),
            })
            .collect();
        if !unnamed.is_empty() && unnamed.iter().all(|t| t.like == "variable") {
            if unnamed.len() == site.targets.len() {
                return "non_function_target";
            }
            return "mixed_targets";
        }
        if unnamed.iter().any(|t| t.like == "wrapped") {
            return "wrapped_value";
        }
        "target_unnamed"
    }

    fn add_use(&mut self, caller: &str, truth: &[String]) {
        let Some((first, rest)) = truth.split_first() else {
            return;
        };
        let impls = self
            .uses
            .entry((caller.to_string(), first.clone()))
            .or_default();
        impls.extend(rest.iter().cloned());
    }

    fn finish(mut self) -> Outcome {
        let callers: BTreeSet<String> = self.namer.callers().map(str::to_string).collect();
        let covered: BTreeSet<String> = callers
            .iter()
            .filter(|c| !self.uncovered.contains(*c))
            .cloned()
            .collect();
        self.report.covered_callers = covered.len();
        self.report.uncovered_callers = callers.len() - covered.len();

        self.recall.sort_by(|a, b| {
            (&a.caller, &a.truth, &a.name, &a.site, &a.construct).cmp(&(
                &b.caller,
                &b.truth,
                &b.name,
                &b.site,
                &b.construct,
            ))
        });
        // One row per site. A site bound twice (one name read as a call and a
        // value at one position) is one row.
        let before = self.recall.len();
        self.recall.dedup_by(|b, a| {
            a.caller == b.caller && a.name == b.name && a.truth == b.truth && a.site == b.site
        });
        self.report.recall_rows = self.recall.len();
        self.report.recall_rows_collapsed = before - self.recall.len();

        let uses: Vec<Use> = self
            .uses
            .into_iter()
            .filter(|((caller, _), _)| covered.contains(caller))
            .map(|((caller, callee), impls)| Use {
                caller,
                callee,
                impls: impls.into_iter().collect(),
            })
            .collect();
        Outcome {
            labels: Labels {
                recall: self.recall,
                oracle: vec![Oracle {
                    language: LANGUAGE.to_string(),
                    covered_callers: covered.into_iter().collect(),
                    uses,
                }],
                dead: Vec::new(),
            },
            report: self.report,
            trace: self.trace.unwrap_or_default(),
            site_callers: self.site_callers,
        }
    }
}
