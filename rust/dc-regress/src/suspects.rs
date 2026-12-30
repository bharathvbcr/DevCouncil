//! The analysis itself: symptom to ranked suspects.
//!
//! The order of operations is the argument. A blame-first tool reads a file's
//! gutter and ranks by recency; this reads the *graph* first, so that the only
//! lines ever blamed are the ones belonging to symbols the symptom actually
//! depends on. Everything else in the file is noise by construction, and not
//! blaming it is both cheaper and more accurate.
//!
//! Every step can fail on its own, and each failure is recorded rather than
//! folded into an empty result. A report with an empty suspect list and an
//! empty `unavailable` means "nothing in the window touched the cone". A
//! report with an empty suspect list and a populated `unavailable` means
//! something could not be examined. Those are different answers and the type
//! keeps them different.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::blame::blame_file_with_program;
use crate::blob::BlobReader;
use crate::budget::Budget;
use crate::history::{commit_window_with_program, HistoryRefusal};
use crate::join::{attribute, Attribution};
use crate::rank::{rank, rank_fused, BlameRecencyInput, RankInputs, TouchedSymbol};
use crate::{CodeGraph, SuspectReport, Unavailable, WalkCompleteness, WalkReasonCollector};

/// Maximum targets unioned when `SymptomAmbiguous` is recorded.
pub const MAX_AMBIGUOUS_TARGETS: usize = 32;

/// Static cones at or below this symbol count trigger symptom-file blame
/// recency fusion via [`rank_fused`].
pub const SMALL_CONE_THRESHOLD: usize = 8;

/// How deep the dependency walk goes by default.
///
/// Three edges covers the overwhelming majority of real "this broke that"
/// relationships while keeping the blamed-file set small. A walk stopped by
/// this cap reports `ConeIncomplete` rather than presenting a lower bound as
/// the whole cone.
pub const DEFAULT_CONE_DEPTH: u32 = 3;

/// Most files that will be blamed for one question.
///
/// A cone that spans more files than this is not a useful answer anyway — the
/// point of the cone is that it is small — and blaming them all is the
/// unbounded work this cap exists to prevent.
pub const MAX_BLAMED_FILES: usize = 200;

/// The files a cone occupies, nearest first.
///
/// A file's rank is the smallest distance of any cone symbol it holds, and ties
/// break on the path so the order is total. Pulled out as its own function
/// because of [`MAX_BLAMED_FILES`]: when the cap trims, *which* files survive
/// is the difference between a trimmed answer made of the most likely causes
/// and one made of whatever sorted first alphabetically.
fn cone_files_nearest_first(cone: &BTreeMap<String, (String, u32)>) -> Vec<&str> {
    let mut nearest: BTreeMap<&str, u32> = BTreeMap::new();
    for (file, distance) in cone.values() {
        nearest
            .entry(file.as_str())
            .and_modify(|held| *held = (*held).min(*distance))
            .or_insert(*distance);
    }
    let mut files: Vec<&str> = nearest.keys().copied().collect();
    files.sort_by(|left, right| nearest[left].cmp(&nearest[right]).then(left.cmp(right)));
    files
}

/// Run the analysis.
pub fn suspects<G: CodeGraph>(
    repo: &Path,
    graph: &G,
    symptom: &str,
    since: &str,
    until: &str,
    depth: u32,
) -> SuspectReport {
    suspects_with_program(
        std::ffi::OsStr::new("git"),
        repo,
        graph,
        symptom,
        since,
        until,
        depth,
    )
}

#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn suspects_with_program<G: CodeGraph>(
    program: &std::ffi::OsStr,
    repo: &Path,
    graph: &G,
    symptom: &str,
    since: &str,
    until: &str,
    depth: u32,
) -> SuspectReport {
    suspects_bounded(
        program,
        repo,
        graph,
        symptom,
        since,
        until,
        depth,
        &Budget::default(),
    )
}

/// [`suspects_with_program`] under a [`Budget`]: a deadline and a cancel hook
/// for the whole analysis. A budget that runs out ends the walk over blamed
/// files and says so as [`Unavailable::BudgetExhausted`].
#[doc(hidden)]
#[allow(clippy::too_many_arguments)]
pub fn suspects_bounded<G: CodeGraph>(
    program: &std::ffi::OsStr,
    repo: &Path,
    graph: &G,
    symptom: &str,
    since: &str,
    until: &str,
    depth: u32,
    budget: &Budget,
) -> SuspectReport {
    // One config listing per repository for the whole analysis, not one per read.
    let _config = dc_proc::config_scope();
    let mut unavailable: Vec<Unavailable> = Vec::new();

    // 1. What does the symptom name?
    let mut targets = graph.resolve_symptom(symptom);
    targets.sort();
    targets.dedup();
    if targets.is_empty() {
        return SuspectReport::refused(
            symptom.to_string(),
            vec![Unavailable::SymptomNotFound {
                symptom: symptom.to_string(),
            }],
        );
    }
    let was_ambiguous = targets.len() > 1;
    if was_ambiguous {
        let total = targets.len();
        let candidates: Vec<String> = targets
            .iter()
            .take(crate::MAX_LISTED_ALTERNATIVES)
            .cloned()
            .collect();
        let omitted = total.saturating_sub(candidates.len());
        unavailable.push(Unavailable::SymptomAmbiguous {
            symptom: symptom.to_string(),
            candidates,
            omitted,
        });
        if total > MAX_AMBIGUOUS_TARGETS {
            targets.truncate(MAX_AMBIGUOUS_TARGETS);
            unavailable.push(Unavailable::TargetsCapped {
                analysed: MAX_AMBIGUOUS_TARGETS,
                matched: total,
            });
        }
    }

    // 2. What does it depend on? Cones from several targets are unioned by
    //    qualified name, keeping the *shortest* distance — a symbol reachable
    //    from two targets is as close as its closest route.
    let mut cone: BTreeMap<String, (String, u32)> = BTreeMap::new();
    let mut cone_completeness = WalkReasonCollector::default();
    for (traced, target) in targets.iter().enumerate() {
        // A cone is one unit of graph work and an ambiguous symptom asks for
        // many. Once the budget is gone no blame could follow either.
        if let Err(stop) = budget.check() {
            unavailable.push(Unavailable::BudgetExhausted {
                reason: stop.describe(),
                completed: traced,
                total: targets.len(),
            });
            return SuspectReport::refused(symptom.to_string(), unavailable);
        }
        let (entries, completeness) = graph.cone(target, depth);
        cone_completeness.merge(completeness);
        for entry in entries {
            cone.entry(entry.qualified_name)
                .and_modify(|held| {
                    if entry.distance < held.1 {
                        *held = (entry.file_path.clone(), entry.distance);
                    }
                })
                .or_insert((entry.file_path, entry.distance));
        }
    }
    if cone.is_empty() {
        unavailable.push(Unavailable::GraphEmpty {
            reason: format!(
                "`{symptom}` resolved to {} symbol(s) but the graph gives them no \
                 dependencies and not even themselves, which an unbuilt or empty index \
                 also reports",
                targets.len()
            ),
        });
        return SuspectReport::refused(symptom.to_string(), unavailable);
    }
    if let WalkCompleteness::Incomplete { reason } = cone_completeness.finish() {
        unavailable.push(Unavailable::ConeIncomplete {
            depth,
            reached: cone.len(),
            reason,
        });
    }
    let cone_size = cone.len();

    // 3. Which commits are candidates?
    let window = match commit_window_with_program(program, repo, since, until) {
        Ok(window) => window,
        Err(HistoryRefusal::GitUnavailable { reason }) => {
            unavailable.push(Unavailable::GitUnavailable { reason });
            return SuspectReport::refused(symptom.to_string(), unavailable);
        }
        Err(other) => {
            unavailable.push(Unavailable::GitUnavailable {
                reason: other.describe(),
            });
            return SuspectReport::refused(symptom.to_string(), unavailable);
        }
    };
    if window.capped {
        unavailable.push(Unavailable::WindowCapped {
            considered: window.commits.len(),
            cap: crate::history::COMMIT_CAP,
        });
    }
    let in_window: BTreeSet<&str> = window.commits.iter().map(String::as_str).collect();

    // 4. Blame only the files the cone actually occupies, **nearest first**.
    //
    // The order matters because of the cap below. Iterating a set of paths
    // would blame whichever 200 files sort first alphabetically, so a cone
    // spanning 300 files would drop the ones closest to the symptom in favour
    // of whatever happens to begin with `a`. Ranking by each file's nearest
    // cone symbol keeps a trimmed answer made of the most likely causes, which
    // is the same rule `affected_tests` applies to a budget-trimmed test list.
    let files = cone_files_nearest_first(&cone);
    let symptom_files: BTreeSet<&str> = cone
        .values()
        .filter(|(_, distance)| *distance == 0)
        .map(|(file, _)| file.as_str())
        .collect();

    let mut blamed_symbols = 0usize;
    // commit -> (author, time, touched symbols)
    let mut per_commit: BTreeMap<String, (String, i64, Vec<TouchedSymbol>)> = BTreeMap::new();
    // commit -> (author, max_author_time, total_lines) across distance-0 symptom files
    let mut symptom_blame: BTreeMap<String, (String, i64, u32)> = BTreeMap::new();

    // One reader for every file, and `until` resolved to a commit id once: each
    // blame below would otherwise resolve the same revision again.
    let local;
    let blobs = match graph.blob_reader() {
        Some(shared) if shared.reads(program, repo) => shared,
        _ => {
            local = BlobReader::new(program, repo);
            &local
        }
    };
    let until_oid = match blobs.commit(until) {
        Ok(oid) => oid,
        Err(refusal) => {
            unavailable.push(Unavailable::GitUnavailable {
                reason: refusal.describe(),
            });
            return SuspectReport::refused(symptom.to_string(), unavailable);
        }
    };
    let blamed_files = files.len().min(MAX_BLAMED_FILES);
    for (examined, file) in files.iter().take(MAX_BLAMED_FILES).enumerate() {
        if let Err(stop) = budget.check() {
            unavailable.push(Unavailable::BudgetExhausted {
                reason: stop.describe(),
                completed: examined,
                total: blamed_files,
            });
            break;
        }
        let (symbols, spans_basis) = graph.symbols_in(file);
        // Only the cone's symbols. A file usually holds many more, and blaming
        // lines for symbols that cannot reach the symptom is the noise this
        // whole design exists to avoid.
        let wanted: Vec<crate::GraphSymbol> = symbols
            .into_iter()
            .filter(|symbol| cone.contains_key(&symbol.qualified_name))
            .collect();
        if wanted.is_empty() {
            continue;
        }

        if let crate::BlobIdentity::Unreadable { reason } = &spans_basis {
            unavailable.push(Unavailable::BlameRefused {
                path: (*file).to_string(),
                reason: reason.clone(),
            });
            continue;
        }

        let resolved = match blobs.read(&until_oid, file) {
            Ok(resolved) => resolved,
            Err(refusal) => {
                unavailable.push(Unavailable::BlameRefused {
                    path: (*file).to_string(),
                    reason: refusal.describe(),
                });
                continue;
            }
        };

        let mut file_blame = match blame_file_with_program(program, repo, &until_oid, file) {
            Ok(blame) => blame,
            Err(refusal) => {
                unavailable.push(Unavailable::BlameRefused {
                    path: (*file).to_string(),
                    reason: refusal.describe(),
                });
                continue;
            }
        };
        // The blame and the content were resolved from the same rev and path,
        // so they are the same object. Stamping the identity here — where both
        // halves are in hand — is what lets `attribute` check rather than
        // assume.
        file_blame.basis = resolved.identity.clone();

        match attribute(&wanted, &spans_basis, &file_blame, &resolved.content) {
            Attribution::BasisMismatch {
                path,
                spans_taken_against,
                lines_built_from,
            } => {
                unavailable.push(Unavailable::BlobMismatch {
                    path,
                    spans_taken_against,
                    lines_built_from,
                });
                continue;
            }
            Attribution::Attributed(rows) => {
                if symptom_files.contains(*file) {
                    for line in &file_blame.lines {
                        if line.uncommitted || !in_window.contains(line.commit.as_str()) {
                            continue;
                        }
                        symptom_blame
                            .entry(line.commit.clone())
                            .and_modify(|(author, author_time, lines)| {
                                if line.author_time > *author_time {
                                    *author_time = line.author_time;
                                    *author = line.author.clone();
                                }
                                *lines = lines.saturating_add(1);
                            })
                            .or_insert_with(|| (line.author.clone(), line.author_time, 1));
                    }
                }
                blamed_symbols += rows.len();
                for row in rows {
                    let Some((_, distance)) = cone.get(&row.qualified_name) else {
                        continue;
                    };
                    for touch in row.commits {
                        if !in_window.contains(touch.commit.as_str()) {
                            continue;
                        }
                        let entry = per_commit.entry(touch.commit.clone()).or_insert_with(|| {
                            (touch.author.clone(), touch.author_time, Vec::new())
                        });
                        entry.2.push(TouchedSymbol {
                            qualified_name: row.qualified_name.clone(),
                            file_path: row.file_path.clone(),
                            distance: *distance,
                            lines: touch.lines,
                            body_changed: graph.body_changed(&row.qualified_name, &touch.commit),
                        });
                    }
                }
            }
        }
    }
    if files.len() > MAX_BLAMED_FILES {
        unavailable.push(Unavailable::FilesCapped {
            blamed: MAX_BLAMED_FILES,
            in_cone: files.len(),
            cap: MAX_BLAMED_FILES,
        });
    }

    let graph_inputs: Vec<RankInputs> = per_commit
        .into_iter()
        .map(|(commit, (author, author_time, touched))| RankInputs {
            commit,
            author,
            author_time,
            touched,
        })
        .collect();
    let ranked = if cone_size <= SMALL_CONE_THRESHOLD || graph_inputs.is_empty() || was_ambiguous {
        let blame_inputs: Vec<BlameRecencyInput> = symptom_blame
            .into_iter()
            .map(|(commit, (author, author_time, lines))| BlameRecencyInput {
                commit,
                author,
                author_time,
                lines,
            })
            .collect();
        rank_fused(graph_inputs, blame_inputs)
    } else {
        rank(graph_inputs)
    };

    SuspectReport::new(
        symptom.to_string(),
        ranked,
        cone_size,
        blamed_symbols,
        unavailable,
    )
    .with_resolved_targets(targets)
}

#[cfg(test)]
mod tests {
    use super::{cone_files_nearest_first, MAX_BLAMED_FILES};
    use std::collections::BTreeMap;

    fn cone(entries: &[(&str, &str, u32)]) -> BTreeMap<String, (String, u32)> {
        entries
            .iter()
            .map(|(symbol, file, distance)| (symbol.to_string(), (file.to_string(), *distance)))
            .collect()
    }

    #[test]
    fn a_file_ranks_by_its_nearest_cone_symbol() {
        let cone = cone(&[("zzz.rs::near", "zzz.rs", 0), ("aaa.rs::far", "aaa.rs", 5)]);
        assert_eq!(
            cone_files_nearest_first(&cone),
            vec!["zzz.rs", "aaa.rs"],
            "distance decides before the path does; sorting by path alone would \
             put the far file first"
        );
    }

    #[test]
    fn a_file_holding_both_near_and_far_symbols_ranks_by_the_near_one() {
        let cone = cone(&[
            ("mixed.rs::far", "mixed.rs", 9),
            ("mixed.rs::near", "mixed.rs", 1),
            ("other.rs::mid", "other.rs", 4),
        ]);
        assert_eq!(
            cone_files_nearest_first(&cone),
            vec!["mixed.rs", "other.rs"]
        );
    }

    #[test]
    fn ties_break_on_the_path_so_the_order_is_total() {
        let cone = cone(&[
            ("b.rs::x", "b.rs", 2),
            ("a.rs::y", "a.rs", 2),
            ("c.rs::z", "c.rs", 2),
        ]);
        assert_eq!(
            cone_files_nearest_first(&cone),
            vec!["a.rs", "b.rs", "c.rs"]
        );
    }

    /// The property the ordering exists for. Past the cap the analysis blames a
    /// prefix, and that prefix must be the nearest files rather than an
    /// alphabetical accident.
    #[test]
    fn the_cap_keeps_the_nearest_files() {
        let mut built: BTreeMap<String, (String, u32)> = BTreeMap::new();
        // Distant files whose names sort first.
        for index in 0..MAX_BLAMED_FILES {
            built.insert(
                format!("aaa{index:04}.rs::far"),
                (format!("aaa{index:04}.rs"), 9u32),
            );
        }
        // One adjacent file whose name sorts last.
        built.insert("zzz.rs::near".to_string(), ("zzz.rs".to_string(), 0));

        let ordered = cone_files_nearest_first(&built);
        let kept: Vec<&str> = ordered.into_iter().take(MAX_BLAMED_FILES).collect();
        assert_eq!(
            kept[0], "zzz.rs",
            "the file adjacent to the symptom is examined first"
        );
        assert!(
            kept.contains(&"zzz.rs"),
            "and it survives a cap that drops {MAX_BLAMED_FILES} distant ones"
        );
    }

    struct MockGraph {
        targets: Vec<String>,
        cones: BTreeMap<String, Vec<crate::ConeEntry>>,
        symbols: BTreeMap<String, (Vec<crate::GraphSymbol>, crate::BlobIdentity)>,
    }

    impl crate::CodeGraph for MockGraph {
        fn resolve_symptom(&self, _symptom: &str) -> Vec<String> {
            self.targets.clone()
        }

        fn cone(
            &self,
            symbol: &str,
            _max_depth: u32,
        ) -> (Vec<crate::ConeEntry>, crate::WalkCompleteness) {
            (
                self.cones.get(symbol).cloned().unwrap_or_default(),
                crate::WalkCompleteness::Complete,
            )
        }

        fn symbols_in(&self, file_path: &str) -> (Vec<crate::GraphSymbol>, crate::BlobIdentity) {
            self.symbols
                .get(file_path)
                .cloned()
                .unwrap_or_else(|| (Vec::new(), crate::BlobIdentity::Unknown))
        }

        fn body_changed(&self, _symbol: &str, _commit: &str) -> Option<bool> {
            Some(true)
        }

        fn impacted(
            &self,
            _seeds: &[String],
            _depth: u32,
        ) -> (Vec<crate::ConeEntry>, crate::WalkCompleteness) {
            (Vec::new(), crate::WalkCompleteness::Complete)
        }

        fn affected_tests(
            &self,
            _seeds: &[String],
            _depth: u32,
        ) -> (Vec<crate::AffectedTestFile>, crate::WalkCompleteness) {
            (Vec::new(), crate::WalkCompleteness::Complete)
        }
    }

    struct TempRepoDir(std::path::PathBuf);
    impl TempRepoDir {
        fn new(label: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let id = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "dc-regress-exp-test-{}-{label}-{id}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp repo dir");
            Self(path)
        }
        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempRepoDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn init_temp_git_repo(
        label: &str,
        files: &[(&str, &str)],
        second_commit_files: &[(&str, &str)],
    ) -> (TempRepoDir, String, String, BTreeMap<String, String>) {
        let dir = TempRepoDir::new(label);
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .env("GIT_AUTHOR_NAME", "Ada")
                .env("GIT_AUTHOR_EMAIL", "ada@example.com")
                .env("GIT_COMMITTER_NAME", "Ada")
                .env("GIT_COMMITTER_EMAIL", "ada@example.com")
                .env("GIT_AUTHOR_DATE", "1700000100 +0000")
                .env("GIT_COMMITTER_DATE", "1700000100 +0000")
                .output()
                .expect("git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        git(&["init", "-q"]);
        for (path, content) in files {
            let full = dir.path().join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&full, content).unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "base"]);
        let base_sha = git(&["rev-parse", "HEAD"]);

        for (path, content) in second_commit_files {
            let full = dir.path().join(path);
            std::fs::write(&full, content).unwrap();
        }
        git(&["add", "."]);
        let out = std::process::Command::new("git")
            .args(["commit", "-q", "-m", "culprit"])
            .current_dir(dir.path())
            .env("GIT_AUTHOR_NAME", "Bob")
            .env("GIT_AUTHOR_EMAIL", "bob@example.com")
            .env("GIT_COMMITTER_NAME", "Bob")
            .env("GIT_COMMITTER_EMAIL", "bob@example.com")
            .env("GIT_AUTHOR_DATE", "1700000200 +0000")
            .env("GIT_COMMITTER_DATE", "1700000200 +0000")
            .output()
            .expect("git commit");
        assert!(out.status.success());
        let head_sha = git(&["rev-parse", "HEAD"]);

        let mut blobs = BTreeMap::new();
        for (path, _) in files {
            let oid = git(&["rev-parse", &format!("HEAD:{path}")]);
            blobs.insert((*path).to_string(), oid);
        }
        (dir, base_sha, head_sha, blobs)
    }

    #[test]
    fn ambiguous_symptom_preserves_caveat_and_unions_targets() {
        let content_a = "fn foo() {\n    let x = 1;\n}\n";
        let content_b_v1 = "fn foo() {\n    let y = 1;\n}\n";
        let content_b_v2 = "fn foo() {\n    let y = 2;\n}\n";
        let (dir, base_sha, head_sha, blobs) = init_temp_git_repo(
            "ambig",
            &[("a.rs", content_a), ("b.rs", content_b_v1)],
            &[("b.rs", content_b_v2)],
        );

        let mut cones = BTreeMap::new();
        cones.insert(
            "a.rs::foo".to_string(),
            vec![crate::ConeEntry {
                qualified_name: "a.rs::foo".to_string(),
                file_path: "a.rs".to_string(),
                distance: 0,
                confidence: 1.0,
            }],
        );
        cones.insert(
            "b.rs::foo".to_string(),
            vec![crate::ConeEntry {
                qualified_name: "b.rs::foo".to_string(),
                file_path: "b.rs".to_string(),
                distance: 0,
                confidence: 1.0,
            }],
        );
        let mut symbols = BTreeMap::new();
        symbols.insert(
            "a.rs".to_string(),
            (
                vec![crate::GraphSymbol {
                    qualified_name: "a.rs::foo".to_string(),
                    file_path: "a.rs".to_string(),
                    span_start: 0,
                    span_end: content_a.len(),
                    body_exact: None,
                }],
                crate::BlobIdentity::Blob(blobs["a.rs"].clone()),
            ),
        );
        symbols.insert(
            "b.rs".to_string(),
            (
                vec![crate::GraphSymbol {
                    qualified_name: "b.rs::foo".to_string(),
                    file_path: "b.rs".to_string(),
                    span_start: 0,
                    span_end: content_b_v2.len(),
                    body_exact: None,
                }],
                crate::BlobIdentity::Blob(blobs["b.rs"].clone()),
            ),
        );
        let graph = MockGraph {
            targets: vec!["a.rs::foo".to_string(), "b.rs::foo".to_string()],
            cones,
            symbols,
        };

        // Preserves ambiguity caveat AND unions bounded multi-target cones to find culprit.
        let report = super::suspects_bounded(
            std::ffi::OsStr::new("git"),
            dir.path(),
            &graph,
            "foo",
            &base_sha,
            &head_sha,
            3,
            &crate::Budget::default(),
        );
        assert!(!report.complete);
        assert!(report
            .unavailable
            .iter()
            .any(|u| matches!(u, crate::Unavailable::SymptomAmbiguous { .. })));
        assert_eq!(report.suspects.len(), 1);
        assert_eq!(report.suspects[0].commit, head_sha);
    }

    fn graph_of(targets: Vec<String>) -> MockGraph {
        MockGraph {
            cones: targets
                .iter()
                .map(|target| {
                    let entry = crate::ConeEntry {
                        qualified_name: target.clone(),
                        file_path: "a.rs".to_string(),
                        distance: 0,
                        confidence: 1.0,
                    };
                    (target.clone(), vec![entry])
                })
                .collect(),
            targets,
            symbols: BTreeMap::new(),
        }
    }

    #[test]
    fn a_cancelled_budget_stops_an_ambiguous_symptom_before_it_traces_any_cone() {
        let graph = graph_of(vec!["a.rs::one".to_string(), "a.rs::two".to_string()]);
        let report = super::suspects_bounded(
            std::ffi::OsStr::new("git"),
            std::path::Path::new("."),
            &graph,
            "foo",
            "HEAD",
            "HEAD",
            3,
            &crate::Budget::default().with_cancel(|| true),
        );
        assert!(!report.complete);
        assert_eq!(report.cone_size, 0, "no cone was traced: {report:?}");
        assert!(report.unavailable.iter().any(|u| matches!(
            u,
            crate::Unavailable::BudgetExhausted {
                completed: 0,
                total: 2,
                ..
            }
        )));
        assert!(report
            .unavailable
            .iter()
            .any(|u| matches!(u, crate::Unavailable::SymptomAmbiguous { .. })));
    }

    #[test]
    fn a_symptom_matching_more_targets_than_are_traced_says_how_many_were() {
        let matched = super::MAX_AMBIGUOUS_TARGETS + 8;
        let graph = graph_of((0..matched).map(|i| format!("a.rs::s{i:02}")).collect());
        let (dir, base_sha, head_sha, _) =
            init_temp_git_repo("capped", &[("a.rs", "one\n")], &[("a.rs", "two\n")]);
        let report = super::suspects_bounded(
            std::ffi::OsStr::new("git"),
            dir.path(),
            &graph,
            "s",
            &base_sha,
            &head_sha,
            3,
            &crate::Budget::default(),
        );
        assert_eq!(report.cone_size, super::MAX_AMBIGUOUS_TARGETS);
        assert!(
            report
                .unavailable
                .contains(&crate::Unavailable::TargetsCapped {
                    analysed: super::MAX_AMBIGUOUS_TARGETS,
                    matched,
                }),
            "{:?}",
            report.unavailable
        );
    }

    #[cfg(unix)]
    /// An ambiguous symptom whose history cannot be read, through a `git` that
    /// fails as `script` says.
    fn refused_for_git(script: &str, label: &str, since: Option<&str>) -> crate::SuspectReport {
        let (dir, base_sha, head_sha, _) =
            init_temp_git_repo(label, &[("a.rs", "one\n")], &[("a.rs", "two\n")]);
        let program = dir.path().join("fake-git");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\nexec git \"$@\"\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let graph = graph_of(vec!["a.rs::one".to_string(), "a.rs::two".to_string()]);
        super::suspects_bounded(
            program.as_os_str(),
            dir.path(),
            &graph,
            "foo",
            since.unwrap_or(&base_sha),
            // A name rather than an id, so that each resolution asks git.
            if since.is_some() { &head_sha } else { "HEAD" },
            3,
            &crate::Budget::default(),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_git_refusal_keeps_the_caveats_recorded_before_it() {
        for (label, script, since) in [
            // The commit window refuses: `since` names nothing.
            ("window", "", Some("no-such-revision")),
            // The window reads; the second resolution of `until` refuses.
            (
                "until",
                "case \"$*\" in *rev-parse*HEAD*) \
                 if [ -e \"$0.seen\" ]; then exit 1; fi; : > \"$0.seen\";; esac",
                None,
            ),
        ] {
            let report = refused_for_git(script, label, since);
            let has =
                |wanted: fn(&crate::Unavailable) -> bool| report.unavailable.iter().any(wanted);
            assert!(
                has(|u| matches!(u, crate::Unavailable::GitUnavailable { .. })),
                "{label}: {:?}",
                report.unavailable
            );
            assert!(
                has(|u| matches!(u, crate::Unavailable::SymptomAmbiguous { .. })),
                "{label}: {:?}",
                report.unavailable
            );
        }
    }

    #[test]
    fn empty_cone_fuses_symptom_file_blame_recency() {
        let v1 = "const MAGIC: i32 = 1;\nfn sym() {\n    let ok = true;\n}\n";
        let v2 = "const MAGIC: i32 = 2;\nfn sym() {\n    let ok = true;\n}\n";
        let (dir, base_sha, head_sha, blobs) =
            init_temp_git_repo("empty", &[("m.rs", v1)], &[("m.rs", v2)]);

        let sym_start = v2.find("fn sym").unwrap();
        let mut cones = BTreeMap::new();
        cones.insert(
            "m.rs::sym".to_string(),
            vec![crate::ConeEntry {
                qualified_name: "m.rs::sym".to_string(),
                file_path: "m.rs".to_string(),
                distance: 0,
                confidence: 1.0,
            }],
        );
        let mut symbols = BTreeMap::new();
        symbols.insert(
            "m.rs".to_string(),
            (
                vec![crate::GraphSymbol {
                    qualified_name: "m.rs::sym".to_string(),
                    file_path: "m.rs".to_string(),
                    span_start: sym_start,
                    span_end: v2.len(),
                    body_exact: None,
                }],
                crate::BlobIdentity::Blob(blobs["m.rs"].clone()),
            ),
        );
        let graph = MockGraph {
            targets: vec!["m.rs::sym".to_string()],
            cones,
            symbols,
        };

        // Commit only touched MAGIC outside sym(), so distance-0 symptom-file blame
        // recency fusion surfaces head_sha.
        let report = super::suspects_bounded(
            std::ffi::OsStr::new("git"),
            dir.path(),
            &graph,
            "m.rs::sym",
            &base_sha,
            &head_sha,
            3,
            &crate::Budget::default(),
        );
        assert_eq!(report.suspects.len(), 1);
        assert_eq!(report.suspects[0].commit, head_sha);
    }
}
