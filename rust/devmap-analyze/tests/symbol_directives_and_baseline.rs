//! Tests for symbol-scoped suppression directives (`devmap:allow-dead`,
//! `devmap:allow-clone`), `ExcludedPopulation` accounting, clone denominator
//! preservation, deterministic baseline files, and backward compatibility with
//! `devcouncil: allow-unwired`.

use std::collections::BTreeSet;

use devmap_analyze::{
    analyze, candidates_from_extractions, group_clones_detailed, Baseline, BaselineCloneEntry,
    CloneKind, ExcludedPopulation, ALLOW_DEAD_MISSING_REASON_WARNING, BASELINE_SCHEMA_VERSION,
};
use devmap_extract::extract_file;
use devmap_extract::wiring::ALLOW_UNWIRED;
use devmap_resolve::Resolver;

fn run_analysis(
    files: &[(&str, &str)],
) -> (
    Vec<devmap_extract::model::Extraction>,
    devmap_analyze::AnalysisSummary,
) {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    (extractions, analysis)
}

#[test]
fn allow_dead_exempts_only_target_function_and_records_excluded_population() {
    let source = "\
# devmap:allow-dead: invoked dynamically by plugin registry
def plugin_hook():
    return 1

def actually_dead():
    return 2
";
    let (_, analysis) = run_analysis(&[
        ("setup.py", "from setuptools import setup\n\nsetup()\n"),
        ("pkg/hooks.py", source),
    ]);

    let active: Vec<&str> = analysis
        .dead_symbols
        .iter()
        .filter(|r| !r.is_exempt)
        .map(|r| r.symbol_name.as_str())
        .collect();
    assert!(
        active.contains(&"actually_dead"),
        "sibling uncalled function must still report as dead: {active:?}"
    );
    assert!(
        !active.contains(&"plugin_hook"),
        "annotated function must be exempt: {active:?}"
    );

    let exempt = analysis
        .dead_symbols
        .iter()
        .find(|r| r.symbol_name == "plugin_hook")
        .expect("plugin_hook row");
    assert!(exempt.is_exempt);
    assert!(
        exempt
            .exemption_reason
            .as_deref()
            .unwrap_or("")
            .contains("invoked dynamically by plugin registry"),
        "reason={:?}",
        exempt.exemption_reason
    );

    let pop = ExcludedPopulation::from_grouped_rows(
        analysis
            .dead_symbols
            .iter()
            .filter(|r| r.is_exempt)
            .map(|r| ("python".to_string(), r.exemption_reason.clone(), 1)),
    );
    assert_eq!(pop.exempt, 1, "pop={pop:?}");
    assert_eq!(
        pop.languages[0].by_reason.get("allow_dead").copied(),
        Some(1),
        "ExcludedPopulation must count allow_dead under exempt: {pop:?}"
    );
}

#[test]
fn bare_allow_dead_does_not_suppress_and_emits_missing_reason_warning() {
    let source = "\
# devmap:allow-dead
def orphan():
    return 42
";
    let (_, analysis) = run_analysis(&[
        ("setup.py", "from setuptools import setup\n\nsetup()\n"),
        ("pkg/orphan.py", source),
    ]);

    let row = analysis
        .dead_symbols
        .iter()
        .find(|r| r.symbol_name == "orphan")
        .expect("orphan row");
    assert!(
        !row.is_exempt,
        "bare devmap:allow-dead must NOT exempt the symbol"
    );
    assert!(
        row.exemption_reason
            .as_deref()
            .unwrap_or("")
            .contains(ALLOW_DEAD_MISSING_REASON_WARNING),
        "bare directive must attach missing-reason warning: {:?}",
        row.exemption_reason
    );
}

#[test]
fn allow_clone_suppresses_member_preserves_denominators_and_detects_stale() {
    let body = concat!(
        "    total = 0\n",
        "    scale = 1\n",
        "    for idx, item in enumerate(items):\n",
        "        if item > 10:\n",
        "            total += (item * 2) + idx\n",
        "            scale += 1\n",
        "        elif item > 5:\n",
        "            total += (item + 1) * scale\n",
        "        else:\n",
        "            total -= item + idx\n",
        "    if scale > 1:\n",
        "        total = total // scale\n",
        "    return total\n",
    );
    let src_a = format!(
        "# devmap:allow-clone: intentionally mirrored across v1/v2 adapters\ndef compute_a(items):\n{body}\n"
    );
    let src_b = format!("def compute_b(items):\n{body}\n");
    let src_unique = "\
# devmap:allow-clone: leftover from removed duplicate
def unique_fn(values, bias):
    acc = []
    running = bias
    for index, value in enumerate(values):
        if value % 2 == 0:
            running += value + index
            acc.append(running)
        elif value % 3 == 0:
            running -= value * index
            acc.append(running)
        else:
            acc.append(value - index + bias)
    return acc, running
";

    let extractions = vec![
        extract_file("pkg/a.py", &src_a),
        extract_file("pkg/b.py", &src_b),
        extract_file("pkg/c.py", src_unique),
    ];
    let candidates = candidates_from_extractions(&extractions);
    let unsigned_symbols = 5;
    let total_signed = candidates.len();
    assert!(total_signed >= 3, "expected at least 3 signed candidates");

    let detailed = group_clones_detailed(&candidates, unsigned_symbols);
    // Denominator is preserved even though compute_a is suppressed.
    assert_eq!(detailed.summary.signed_symbols, total_signed);
    assert_eq!(detailed.summary.unsigned_symbols, unsigned_symbols);
    // compute_a + compute_b was a 2-member clone group; suppressing compute_a drops the group.
    assert!(
        detailed.summary.groups.is_empty(),
        "suppressing one member of a 2-member clone group should leave no active group: {:?}",
        detailed.summary.groups
    );
    // compute_a was actively suppressed (had a clone peer compute_b).
    assert_eq!(
        detailed.inline_suppressed.len(),
        1,
        "{:?}",
        detailed.inline_suppressed
    );
    assert_eq!(
        detailed.inline_suppressed[0].symbol_name.as_deref(),
        Some("compute_a")
    );
    assert_eq!(
        detailed.inline_suppressed[0].reason.as_deref(),
        Some("intentionally mirrored across v1/v2 adapters")
    );
    // unique_fn had no clone peer -> stale directive.
    assert_eq!(
        detailed.stale_directives.len(),
        1,
        "{:?}",
        detailed.stale_directives
    );
    assert_eq!(detailed.stale_directives[0].1, "pkg/c.py::unique_fn");
}

#[test]
fn baseline_json_is_deterministic_and_preserves_other_section() {
    let dir = std::env::temp_dir().join(format!("devmap-baseline-unit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(".devmap/baseline.json");

    Baseline::write_dead_section(
        &path,
        BTreeSet::from(["b.py::z_fn".to_string(), "a.py::a_fn".to_string()]),
    )
    .unwrap();

    Baseline::write_clones_section(
        &path,
        BTreeSet::from([
            BaselineCloneEntry {
                kind: CloneKind::Structural,
                signature: 200,
            },
            BaselineCloneEntry {
                kind: CloneKind::Exact,
                signature: 100,
            },
        ]),
    )
    .unwrap();

    let loaded = Baseline::load_from_path(&path).unwrap();
    assert_eq!(loaded.version, BASELINE_SCHEMA_VERSION);
    let dead_vec: Vec<&str> = loaded.dead_symbols.iter().map(String::as_str).collect();
    assert_eq!(dead_vec, vec!["a.py::a_fn", "b.py::z_fn"]);
    let clones_vec: Vec<BaselineCloneEntry> = loaded.clones.iter().copied().collect();
    assert_eq!(clones_vec.len(), 2);
    assert_eq!(clones_vec[0].kind, CloneKind::Exact);
    assert_eq!(clones_vec[0].signature, 100);
    assert_eq!(clones_vec[1].kind, CloneKind::Structural);
    assert_eq!(clones_vec[1].signature, 200);

    // Re-writing dead section preserves clones section and produces identical JSON.
    let first_bytes = std::fs::read_to_string(&path).unwrap();
    Baseline::write_dead_section(
        &path,
        BTreeSet::from(["b.py::z_fn".to_string(), "a.py::a_fn".to_string()]),
    )
    .unwrap();
    let second_bytes = std::fs::read_to_string(&path).unwrap();
    assert_eq!(first_bytes, second_bytes);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn allow_unwired_remains_backward_compatible() {
    let source = format!("# {ALLOW_UNWIRED}: legacy plugin entry\ndef legacy():\n    return 1\n");
    let (_, analysis) = run_analysis(&[
        ("setup.py", "from setuptools import setup\n\nsetup()\n"),
        ("pkg/legacy.py", &source),
    ]);
    let row = analysis
        .dead_symbols
        .iter()
        .find(|r| r.symbol_name == "legacy")
        .expect("legacy row");
    assert!(row.is_exempt);
}
