use devmap_query::ResolutionAvailability;

use crate::cli::Cli;
use crate::output::{
    emit_suppressions, emit_text_footer, emit_truncation, emit_unavailable, emit_walk_incomplete,
    open_for_read, ReadStore, SuppressionArgs, TextFooter, WIDEN_BUDGET,
};

#[derive(clap::Args)]
#[group(id = "Dead")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 2000)]
    pub(crate) budget: u32,
    /// Dead-code results under this repository-relative path prefix (repeatable).
    #[arg(long = "path", value_name = "PREFIX")]
    pub(crate) paths: Vec<String>,
    /// Dead-code results in this language, as the index labels it (repeatable).
    #[arg(long = "language", value_name = "LANGUAGE")]
    pub(crate) languages: Vec<String>,
    /// Dead symbols of this kind (repeatable). Case is ignored.
    #[arg(long = "kind", value_name = "KIND")]
    pub(crate) kinds: Vec<String>,
    /// Minimum confidence in [0, 1] for dead-symbol rows.
    #[arg(long, default_value_t = 0.0)]
    pub(crate) min_confidence: f32,
    /// Scope dead-code findings to changes since this git revision (e.g. origin/main, HEAD~1).
    #[arg(long, value_name = "REV")]
    pub(crate) since: Option<String>,
    /// Diff HEAD against the persisted generation for `--since` instead of filtering to touched files.
    #[arg(long, default_value_t = false)]
    pub(crate) delta: bool,
    #[command(flatten)]
    pub(crate) suppression: SuppressionArgs,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        budget,
        paths,
        languages,
        kinds,
        min_confidence,
        since,
        delta,
        suppression,
    } = args;
    let filter = devmap_query::NameQueryFilter::new(paths, languages, kinds)?;
    let store = open_for_read(cli)?;
    let options = devmap_query::DeadQueryOptions {
        filter: filter.as_ref(),
        min_confidence: *min_confidence,
        since: since.as_deref(),
        delta: *delta,
    };
    let payload =
        store
            .engine()
            .dead_symbols_suppressed(*budget, &options, &suppression.options())?;
    if cli.json {
        store.emit_answer(cli, serde_json::to_value(&payload)?)?;
    } else {
        emit_dead(&payload, cli.verbose, &store)?;
    }
    Ok(())
}

fn emit_dead(
    resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>,
    verbose: bool,
    store: &ReadStore,
) -> anyhow::Result<()> {
    if let ResolutionAvailability::Unavailable { reason } = &resp.resolution {
        emit_unavailable(reason);
        store.warn_incomplete()?;
        return Ok(());
    }
    if let Some(basis) = resp.delta_basis.as_ref() {
        let mode = match basis.mode {
            devmap_query::DeltaMode::Touched => "touched",
            devmap_query::DeltaMode::Delta => "delta",
        };
        let base_sha = basis.base_sha.as_deref().unwrap_or("unresolved");
        outln!(
            "delta basis: since={} mode={} base_sha={} base_gen={:?} head_gen={:?}",
            basis.since,
            mode,
            base_sha,
            basis.base_generation_id,
            basis.head_generation_id
        );
        if let Some(reason) = basis.delta_incomplete.as_deref() {
            outln!("delta incomplete: {reason}");
        }
    }
    // Two tiers, named — a single undifferentiated list is how a 0.4
    // `only_ambiguous_callers` row used to read as "safe to delete".
    let (confident, unconfirmed): (Vec<_>, Vec<_>) = resp
        .items
        .iter()
        .partition(|row| row.confidence > devmap_analyze::HIGHEST_DEGRADED_CONFIDENCE);
    if !confident.is_empty() {
        outln!("confident (no inbound evidence):");
        for row in &confident {
            emit_dead_row(row);
        }
    }
    if !unconfirmed.is_empty() {
        outln!(
            "unconfirmed (ambiguous callers, namesake evidence, coverage-capped, an unproven \
             confident tier, or exported but module-private):"
        );
        for row in &unconfirmed {
            emit_dead_row(row);
        }
    }
    if resp.items.is_empty() {
        outln!("(no dead-symbol candidates in budget)");
    }
    emit_truncation(
        resp.shown,
        resp.hidden,
        resp.total,
        resp.truncated,
        Some(WIDEN_BUDGET),
    );
    emit_suppressions(resp.suppressions.as_ref());
    if let Some(reason) = resp.walk_incomplete.as_ref() {
        // The line this warning used to follow with a blank one.
        outln!("");
        emit_walk_incomplete(reason, verbose);
    }
    for line in excluded_lines(resp.excluded.as_ref()) {
        outln!("{line}");
    }
    emit_dead_clusters(resp);
    emit_unreachable_files(resp);
    emit_unwired_candidates(resp);
    emit_text_footer(
        &TextFooter::freshness_and_lane(Some(&resp.source_freshness), Some(store)),
        verbose,
    )
}

/// The population the list never examined, one line per language.
///
/// Printed on every answer, an empty one included: "no candidates" over a
/// corpus whose every uncalled symbol was exported is not a clean bill of
/// health, and the reader must be able to see which of the two it is.
fn excluded_lines(excluded: Option<&devmap_analyze::ExcludedPopulation>) -> Vec<String> {
    let Some(excluded) = excluded else {
        return vec!["\nnot examined: not reported for this answer".to_string()];
    };
    if excluded.languages.is_empty() {
        return vec!["\nnot examined: none — every uncalled symbol was examined".to_string()];
    }
    let mut lines = vec![format!(
        "\nnot examined ({} uncalled symbol(s) spared by visibility, {} by a recorded reason):",
        excluded.not_examined, excluded.exempt
    )];
    for language in &excluded.languages {
        let reasons: Vec<String> = language
            .by_reason
            .iter()
            .filter(|(token, _)| !devmap_analyze::VISIBILITY_TOKENS.contains(&token.as_str()))
            .map(|(token, count)| format!("{token} {count}"))
            .collect();
        let name = if language.language.is_empty() {
            "unknown-language"
        } else {
            language.language.as_str()
        };
        let mut line = format!("  {}: {} exported", name, language.not_examined);
        if !reasons.is_empty() {
            line.push_str(&format!(
                "; {} exempt ({})",
                language.exempt,
                reasons.join(", ")
            ));
        }
        lines.push(line);
    }
    lines
}

fn emit_dead_row(row: &devmap_analyze::DeadSymbolReport) {
    let tag = match row.delta_status {
        Some(devmap_analyze::DeltaStatus::New) => "[new] ",
        Some(devmap_analyze::DeltaStatus::Expanded) => "[expanded] ",
        None => "",
    };
    // "Only tests call this" and "nothing calls this" are different actions:
    // delete the symbol with its tests, or delete the symbol.
    let scope = match row.test_reachability {
        Some(devmap_analyze::TestReachability::TestedOnly) => "  [test-only]",
        Some(devmap_analyze::TestReachability::Unreferenced) | None => "",
    };
    match row.exemption_reason.as_deref() {
        Some(reason) if !reason.is_empty() => outln!(
            "{tag}{:.2}  {}::{}{scope}  ({reason})",
            row.confidence,
            row.file_path,
            row.symbol_name
        ),
        _ => outln!(
            "{tag}{:.2}  {}::{}{scope}",
            row.confidence,
            row.file_path,
            row.symbol_name
        ),
    }
    if let Some(line) = row.evidence.as_ref().map(evidence_line) {
        outln!("{line}");
    }
}

/// The one jump a reader makes before trusting an unconfirmed row.
fn evidence_line(evidence: &devmap_analyze::DeadEvidence) -> String {
    match (
        &evidence.first_path,
        evidence.first_line,
        evidence.first_byte,
    ) {
        (Some(path), Some(line), _) => format!(
            "        {} unbound site(s) name it; first at {path}:{line}",
            evidence.sites
        ),
        (Some(path), None, Some(byte)) => format!(
            "        {} unbound site(s) name it; first at {path} byte {byte}",
            evidence.sites
        ),
        (Some(path), None, None) => format!(
            "        {} unbound site(s) name it; first in {path}",
            evidence.sites
        ),
        (None, _, _) => "        no unbound site names it".to_string(),
    }
}

/// The abandoned cycles, printed beside the single-symbol list rather than
/// inside it.
///
/// One line per cluster with a member sample: a forty-symbol dead subsystem is
/// *one* thing a reader acts on, and forty rows would push real single-symbol
/// findings past the budget. That is the same argument `manifest.rs` already
/// makes for the artifact.
///
/// `None` and an empty list are printed differently on purpose. "No abandoned
/// cycles" is a finding; "this generation predates the pass" is not, and a
/// reader deciding whether to rebuild needs to know which they are looking at.
fn emit_dead_clusters(resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>) {
    for line in dead_cluster_lines(resp) {
        outln!("{line}");
    }
}

/// The lines [`emit_dead_clusters`] prints, built rather than written straight
/// to stdout.
///
/// Split out so the branch order is assertable. The three outcomes read almost
/// alike to a human — "not computed", "not recorded", "none" — and the two that
/// differ by a single word give opposite advice, so which branch wins is the
/// property worth a test rather than a comment.
fn dead_cluster_lines(
    resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>,
) -> Vec<String> {
    // Order matters: a refusal is also an absence, and the rebuild advice below
    // is wrong for it — the next build walks the same oversized graph and
    // refuses again.
    if let Some(reason) = resp.dead_clusters_incomplete.as_ref() {
        return vec![format!("\nabandoned cycles: not computed — {reason}")];
    }
    let Some(clusters) = resp.dead_clusters.as_ref() else {
        return vec![
            "\nabandoned cycles: not recorded for this generation (rebuild with \
             `devmap build` to compute them)"
                .to_string(),
        ];
    };
    if clusters.is_empty() {
        return vec!["\nabandoned cycles: none".to_string()];
    }
    let mut lines = vec![format!(
        "\nabandoned cycles: {} component(s) nothing outside reaches",
        clusters.len()
    )];
    for cluster in clusters {
        let sample: Vec<&str> = cluster
            .members
            .iter()
            .take(DEAD_CLUSTER_SAMPLE)
            .map(String::as_str)
            .collect();
        let more = cluster.size.saturating_sub(sample.len());
        let tail = if more > 0 {
            format!(", +{more} more")
        } else {
            String::new()
        };
        let test_callers = match cluster.test_caller_count {
            Some(n) if n > 0 => format!(" ({n} test-only caller(s))"),
            _ => String::new(),
        };
        lines.push(format!(
            "  {:.2}  {} symbols: {}{}{}",
            cluster.confidence,
            cluster.size,
            sample.join(", "),
            tail,
            test_callers
        ));
    }
    if resp.dead_clusters_truncated > 0 {
        lines.push(format!(
            "  … {} further component(s) were found and not listed",
            resp.dead_clusters_truncated
        ));
    }
    lines
}

fn emit_unreachable_files(resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>) {
    for line in unreachable_file_lines(resp) {
        outln!("{line}");
    }
}

fn unreachable_file_lines(
    resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>,
) -> Vec<String> {
    if let Some(reason) = resp.dead_clusters_incomplete.as_ref() {
        return vec![format!("\nunreachable files: not computed — {reason}")];
    }
    let Some(files) = resp.unreachable_files.as_ref() else {
        return vec![
            "\nunreachable files: not recorded for this generation (rebuild with \
             `devmap build` to compute them)"
                .to_string(),
        ];
    };
    if let Some(detailed) = resp.unreachable_files_detailed.as_ref() {
        if detailed.is_empty() {
            return vec!["\nunreachable files: none".to_string()];
        }
        let mut lines = vec![format!(
            "\nunreachable files: {} file(s) wholly inside abandoned cycles",
            detailed.len()
        )];
        for entry in detailed {
            if let Some(cid) = entry.cluster_id {
                lines.push(format!(
                    "  {}  (confidence: {:.2}, cluster #{cid})",
                    entry.path, entry.confidence
                ));
            } else {
                lines.push(format!(
                    "  {}  (confidence: {:.2})",
                    entry.path, entry.confidence
                ));
            }
        }
        return lines;
    }
    if files.is_empty() {
        return vec!["\nunreachable files: none".to_string()];
    }
    let mut lines = vec![format!(
        "\nunreachable files: {} file(s) wholly inside abandoned cycles",
        files.len()
    )];
    for path in files {
        lines.push(format!("  {path}"));
    }
    lines
}

fn emit_unwired_candidates(resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>) {
    for line in unwired_candidate_lines(resp) {
        outln!("{line}");
    }
}

fn unwired_candidate_lines(
    resp: &devmap_query::Response<devmap_analyze::DeadSymbolReport>,
) -> Vec<String> {
    if let Some(reason) = resp.unwired_incomplete.as_ref() {
        return vec![format!("\nunwired candidates: not computed — {reason}")];
    }
    let Some(paths) = resp.unwired_candidates.as_ref() else {
        return vec![
            "\nunwired candidates: not recorded for this generation (rebuild with \
             `devmap build` to compute them)"
                .to_string(),
        ];
    };
    let mut lines = if let Some(detailed) = resp.unwired_candidates_detailed.as_ref() {
        if detailed.is_empty() {
            vec!["\nunwired candidates: none".to_string()]
        } else {
            let mut out = vec![format!(
                "\nunwired candidates: {} file(s) with no inbound production wiring",
                detailed.len()
            )];
            for cand in detailed {
                out.push(format!(
                    "  {}  (confidence: {:.2}, reason: {})",
                    cand.path,
                    cand.confidence,
                    cand.reason.as_str()
                ));
            }
            out
        }
    } else if paths.is_empty() {
        vec!["\nunwired candidates: none".to_string()]
    } else {
        let mut out = vec![format!(
            "\nunwired candidates: {} file(s) with no inbound production wiring",
            paths.len()
        )];
        for path in paths {
            out.push(format!("  {path}"));
        }
        out
    };
    if let Some(cov) = resp.unwired_excluded.as_ref() {
        lines.push(format!(
            "  excluded: {} exempt ({} directory-unit), {} not-code, {} import-blind, {} coverage-loss",
            cov.excluded_exempt,
            cov.excluded_directory_unit,
            cov.excluded_not_code,
            cov.excluded_import_blind,
            cov.excluded_coverage_loss,
        ));
    }
    lines
}

/// How many members of a cluster the human readout names before saying how many
/// more there are.
///
/// The producer already caps the stored list at `DEAD_CLUSTER_MEMBER_CAP`; this
/// is the *display* cap, and it is smaller because a terminal line is not a
/// place to read twenty-five qualified names. `cluster.size` is the real count
/// and is printed beside the sample, so a capped sample is never presented as a
/// whole membership.
const DEAD_CLUSTER_SAMPLE: usize = 4;

#[cfg(test)]
mod tests {
    use super::*;

    /// A cluster scan that refused must never print as a scan that found none,
    /// and must never print the rebuild advice.
    ///
    /// The scan has three outcomes and `Option<Vec<_>>` holds two: a graph past
    /// `DEAD_CLUSTER_MAX_NODES` comes back with an *empty* cluster list beside
    /// a refusal flag. Mapping it field-for-field renders "too large to walk"
    /// as "no abandoned subsystems", and the human line under it tells the
    /// reader to rebuild — which walks the same graph and refuses again.
    ///
    /// All four states are asserted together because what is being pinned is
    /// the *branch order*, and a test of one branch cannot see an ordering.
    #[test]
    fn a_refused_cluster_scan_prints_neither_none_nor_rebuild_advice() {
        fn response(
            clusters: Option<Vec<devmap_analyze::DeadClusterReport>>,
            incomplete: Option<&str>,
        ) -> devmap_query::Response<devmap_analyze::DeadSymbolReport> {
            devmap_query::Response {
                index_state: devmap_query::IndexState::Ready,
                recovery_action: None,
                source_freshness: devmap_query::SourceFreshness::unverified(
                    "whole-tree source freshness was not checked for this answer",
                ),
                items: Vec::new(),
                shown: 0,
                hidden: 0,
                total: 0,
                truncated: false,
                tokens_used: 0,
                resolution: devmap_query::ResolutionAvailability::Available,
                walk_incomplete: None,
                honesty: devmap_query::HonestySummary::default(),
                rungs: None,
                access_accounting: None,
                dead_clusters: clusters,
                dead_clusters_truncated: 0,
                dead_clusters_incomplete: incomplete.map(str::to_string),
                unreachable_files: None,
                unreachable_files_detailed: None,
                unwired_candidates: None,
                unwired_candidates_detailed: None,
                unwired_excluded: None,
                unwired_incomplete: None,
                excluded: None,
                unresolved_namesakes: None,
                note: None,
                scope: None,
                recovery: None,
                delta_basis: None,
                suppressions: None,
            }
        }
        let joined = |resp| dead_cluster_lines(&resp).join("\n");

        // 1. Refused: the reason, and neither of the other two readings.
        let refused = joined(response(
            None,
            Some("the call graph exceeded 400000 symbols"),
        ));
        assert!(
            refused.contains("not computed") && refused.contains("400000"),
            "a refusal must say so and say why: {refused:?}"
        );
        assert!(
            !refused.contains("none") && !refused.contains("rebuild"),
            "a refused scan is neither an empty finding nor a stale generation: {refused:?}"
        );

        // 2. Refused *and* holding a list — the shape the mapping is written to
        //    make impossible, asserted anyway, because the branch order is what
        //    keeps it impossible at the readout.
        let both = joined(response(Some(Vec::new()), Some("too large")));
        assert!(
            both.contains("not computed"),
            "the refusal wins over a list it also carries: {both:?}"
        );

        // 3. Absent: the generation predates the pass, and rebuilding does help.
        let absent = joined(response(None, None));
        assert!(
            absent.contains("not recorded") && absent.contains("rebuild"),
            "a generation with no scan is the one case rebuilding fixes: {absent:?}"
        );

        // 4. Ran and found none: a finding, and it must not read as either
        //    absence.
        let empty = joined(response(Some(Vec::new()), None));
        assert_eq!(
            empty.trim(),
            "abandoned cycles: none",
            "the pass ran; that is a result, not a caveat"
        );
    }

    #[test]
    fn unreachable_and_unwired_lines_distinguish_populated_empty_absent_and_incomplete() {
        let base = || devmap_query::Response::<devmap_analyze::DeadSymbolReport> {
            index_state: devmap_query::IndexState::Ready,
            recovery_action: None,
            source_freshness: devmap_query::SourceFreshness::unverified("test"),
            items: Vec::new(),
            shown: 0,
            hidden: 0,
            total: 0,
            truncated: false,
            tokens_used: 0,
            resolution: devmap_query::ResolutionAvailability::Available,
            walk_incomplete: None,
            honesty: devmap_query::HonestySummary::default(),
            rungs: None,
            dead_clusters: None,
            dead_clusters_truncated: 0,
            dead_clusters_incomplete: None,
            unreachable_files: None,
            unreachable_files_detailed: None,
            unwired_candidates: None,
            unwired_candidates_detailed: None,
            unwired_excluded: None,
            unwired_incomplete: None,
            excluded: None,
            unresolved_namesakes: None,
            note: None,
            scope: None,
            recovery: None,
            access_accounting: None,
            delta_basis: None,
            suppressions: None,
        };

        // Populated unreachable files & unwired candidates
        let mut populated = base();
        populated.unreachable_files = Some(vec!["src/orphan.py".to_string()]);
        populated.unreachable_files_detailed = Some(vec![devmap_analyze::UnreachableFileEntry {
            path: "src/orphan.py".to_string(),
            confidence: 0.40,
            cluster_id: Some(7),
        }]);
        populated.unwired_candidates = Some(vec!["src/orphan.py".to_string()]);
        populated.unwired_excluded = Some(devmap_analyze::UnwiredExcluded {
            excluded_exempt: 1,
            excluded_not_code: 2,
            ..Default::default()
        });
        let unreach = unreachable_file_lines(&populated).join("\n");
        assert!(
            unreach.contains("unreachable files: 1")
                && unreach.contains("src/orphan.py")
                && unreach.contains("confidence: 0.40")
                && unreach.contains("cluster #7"),
            "got: {unreach}"
        );
        let unwired = unwired_candidate_lines(&populated).join("\n");
        assert!(
            unwired.contains("unwired candidates: 1")
                && unwired.contains("src/orphan.py")
                && unwired.contains("1 exempt")
                && unwired.contains("2 not-code"),
            "got: {unwired}"
        );

        // Empty lists
        let mut empty = base();
        empty.unreachable_files = Some(Vec::new());
        empty.unwired_candidates = Some(Vec::new());
        assert_eq!(
            unreachable_file_lines(&empty).join("\n").trim(),
            "unreachable files: none"
        );
        assert_eq!(
            unwired_candidate_lines(&empty).join("\n").trim(),
            "unwired candidates: none"
        );

        // Incomplete reasons override absence/list
        let mut incomplete = base();
        incomplete.dead_clusters_incomplete = Some("dirty stacked lane".to_string());
        incomplete.unwired_incomplete = Some("dirty stacked lane".to_string());
        assert!(unreachable_file_lines(&incomplete)
            .join("\n")
            .contains("not computed — dirty stacked lane"));
        assert!(unwired_candidate_lines(&incomplete)
            .join("\n")
            .contains("not computed — dirty stacked lane"));

        // Absent without incomplete reason
        let absent = base();
        assert!(unreachable_file_lines(&absent)
            .join("\n")
            .contains("not recorded"));
        assert!(unwired_candidate_lines(&absent)
            .join("\n")
            .contains("not recorded"));
    }
}
