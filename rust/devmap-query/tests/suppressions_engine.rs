//! Suppression of `dead`, `unwired`, `clone` and `bloat` findings at query
//! time: opt-in, counted, and paired with the code the findings are about.
//!
//! Each test names the property it holds. The first group is the one a gate
//! depends on: a query that does not ask for suppression is not touched by
//! anything a repository writes about suppressing.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_extract::model::SuppressionKind;
use devmap_query::{
    provision_stacked_worktree, CloneQueryOptions, DeadQueryOptions, DiagnosticsOptions,
    InvalidParameter, NameQueryFilter, StackedStore, StaleReason, StoreQueryEngine,
    SuppressionOptions, SuppressionSource,
};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-suppress-engine-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write(root: &Path, rel: &str, content: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

fn save(store: &Store, files: &[(&str, &str)]) -> u32 {
    let extractions: Vec<_> = files
        .iter()
        .map(|(rel, src)| extract_file(rel, src))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap()
}

/// A repository on disk with one persisted generation of `files`.
fn repo(label: &str, files: &[(&str, &str)]) -> (TempDirGuard, PathBuf, Store) {
    let guard = TempDirGuard::new(label);
    let root = guard.0.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    for (rel, content) in files {
        write(&root, rel, content);
    }
    let root = root.canonicalize().unwrap();
    let db = devmap_extract::paths::store_path(&root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    store.bind_repo_root(&root).unwrap();
    save(&store, files);
    (guard, root, store)
}

const APPLY: SuppressionOptions<'static> = SuppressionOptions {
    apply: true,
    suppressions_path: None,
    include_suppressed: false,
    audit_suppressions: false,
};

const LIST: SuppressionOptions<'static> = SuppressionOptions {
    apply: true,
    suppressions_path: None,
    include_suppressed: true,
    audit_suppressions: false,
};

const AUDIT: SuppressionOptions<'static> = SuppressionOptions {
    apply: true,
    suppressions_path: None,
    include_suppressed: false,
    audit_suppressions: true,
};

const NO_FILTER: DeadQueryOptions<'static> = DeadQueryOptions {
    filter: None,
    min_confidence: 0.0,
    since: None,
    delta: false,
};

const NO_CHURN: DiagnosticsOptions<'static> = DiagnosticsOptions {
    paths: &[],
    languages: &[],
    kinds: &[],
    min_confidence: 0.0,
    clone_kind: None,
    min_nodes: 0,
    include_tests: false,
    cross_file_only: false,
    min_similarity: devmap_analyze::DEFAULT_NEAR_MIN_SIMILARITY,
    granularity: devmap_analyze::CloneGranularity::Symbols,
    include_churn: false,
    since: None,
    delta: false,
};

const APP: &str =
    "def main_entry():\n    return 1\n\nif __name__ == \"__main__\":\n    main_entry()\n";

fn clone_body(name: &str) -> String {
    format!(
        "def {name}(alpha, beta, gamma, delta):\n\
         \x20   step1 = alpha + beta + 7\n\
         \x20   step2 = step1 * gamma - delta\n\
         \x20   step3 = step2 + alpha * 2\n\
         \x20   if step3 > 10:\n\
         \x20       return step3 - beta\n\
         \x20   return step3 + gamma\n"
    )
}

fn big_function(name: &str) -> String {
    let mut body = format!("def {name}(x):\n    total = 0\n");
    for i in 0..45 {
        body.push_str(&format!("    if x > {i}:\n        total += x * {i} + 1\n"));
    }
    body.push_str("    return total\n");
    body
}

fn names<T>(items: &[T], name: impl Fn(&T) -> &str) -> Vec<String> {
    let mut names: Vec<String> = items.iter().map(|item| name(item).to_string()).collect();
    names.sort();
    names
}

/// Every key named `suppressions`, anywhere in the document.
fn suppression_keys(value: &serde_json::Value, found: &mut usize) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                if key == "suppressions" {
                    *found += 1;
                }
                suppression_keys(inner, found);
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|v| suppression_keys(v, found)),
        _ => {}
    }
}

fn assert_unfiltered_shape<T: serde::Serialize>(report: &T, what: &str) {
    let mut found = 0;
    suppression_keys(&serde_json::to_value(report).unwrap(), &mut found);
    assert_eq!(
        found, 0,
        "{what}: an answer nobody asked to suppress carries no suppression key"
    );
}

/// The fixture every "does the default change" test reads: one finding of
/// each kind, each waived twice over, inline and in the allowlist.
fn waived_everything() -> (TempDirGuard, PathBuf, Store) {
    let hooks = format!(
        "# devmap: allow(unwired, reason=\"loaded by path\")\n\n\
         # devmap: allow(dead, reason=\"called by the host\")\n\
         def on_load():\n    return 2\n\n\
         # devmap: allow(clone, reason=\"kept in step by hand\")\n{}\n\
         # devmap: allow(bloat, reason=\"dispatch table\")\n{}",
        clone_body("left_copy"),
        big_function("big_dispatch"),
    );
    let other = format!("{}\n", clone_body("right_copy"));
    let allow = "\
[[suppressions]]
kind = \"dead\"
path = \"hooks.py\"
reason = \"the whole file is host hooks\"

[[suppressions]]
kind = \"dead\"
path = \"other.py\"
reason = \"scheduled for removal\"

[[suppressions]]
kind = \"unwired\"
path = \"other.py\"
reason = \"scheduled for removal\"
";
    repo(
        "waived",
        &[
            ("app.py", APP),
            ("hooks.py", &hooks),
            ("other.py", &other),
            (".devmap/suppressions.toml", allow),
        ],
    )
}

/// Must-fix (b). A gate calls these queries with no suppression option, and
/// must see what it saw before this feature existed: a change cannot waive
/// its own blockers by adding a comment or an allowlist rule.
#[test]
fn a_query_that_does_not_ask_sees_every_finding() {
    let (_guard, _root, store) = waived_everything();
    let engine = StoreQueryEngine::new(&store);

    let dead = engine.dead_symbols(4000).unwrap();
    let dead_names = names(&dead.items, |row| &row.symbol_name);
    for expected in ["on_load", "left_copy", "big_dispatch", "right_copy"] {
        assert!(
            dead_names.iter().any(|name| name == expected),
            "{expected} is waived in the repository and must still be reported: {dead_names:?}"
        );
    }
    let unwired = dead.unwired_candidates.clone().expect("unwired scan ran");
    assert!(unwired.contains(&"hooks.py".to_string()), "{unwired:?}");
    assert!(unwired.contains(&"other.py".to_string()), "{unwired:?}");
    assert!(dead.suppressions.is_none());
    assert_unfiltered_shape(&dead, "dead");

    let clones = engine.clones(4000, None, 1, None).unwrap();
    assert_eq!(clones.groups.total, 1, "{:?}", clones.groups.items);
    assert!(clones.suppressions.is_none());
    assert_unfiltered_shape(&clones, "clones");

    let bloat = engine.bloat(4000, None, None, None, false).unwrap();
    assert_eq!(
        names(&bloat.oversized_symbols.items, |s| &s.symbol_name),
        ["big_dispatch"]
    );
    assert!(bloat.suppressions.is_none());
    assert_unfiltered_shape(&bloat, "bloat");

    let diagnostics = engine.diagnostics(8000, &[], false).unwrap();
    assert_eq!(diagnostics.dead.total, dead.total);
    assert!(diagnostics.unwired.paths.contains(&"hooks.py".to_string()));
    assert_eq!(diagnostics.clones.groups.total, 1);
    assert_unfiltered_shape(&diagnostics, "diagnostics");

    // The explicit default is the same query.
    let off = SuppressionOptions::default();
    let same = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &off)
        .unwrap();
    assert_eq!(
        serde_json::to_value(&same).unwrap(),
        serde_json::to_value(&dead).unwrap()
    );
}

/// The same fixture, asked to honour its waivers: every section hides what
/// was waived and says how much it hid.
#[test]
fn a_query_that_asks_hides_what_was_waived_and_counts_it() {
    let (_guard, _root, store) = waived_everything();
    let engine = StoreQueryEngine::new(&store);
    let unsuppressed = engine.dead_symbols(4000).unwrap();

    let dead = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &LIST)
        .unwrap();
    let summary = dead.suppressions.clone().expect("asked for");
    let hidden_dead = summary.suppressed_by_kind[&SuppressionKind::Dead];
    assert_eq!(
        dead.total as usize + hidden_dead,
        unsuppressed.total as usize,
        "hidden plus shown is the unsuppressed population"
    );
    assert!(
        !dead
            .items
            .iter()
            .any(|row| row.file_path == "hooks.py" || row.file_path == "other.py"),
        "{:?}",
        dead.items
    );
    assert_eq!(summary.suppressed_by_kind[&SuppressionKind::Unwired], 2);
    let unwired = dead.unwired_candidates.clone().expect("unwired scan ran");
    assert!(!unwired.contains(&"hooks.py".to_string()), "{unwired:?}");
    assert!(!unwired.contains(&"other.py".to_string()), "{unwired:?}");
    assert_eq!(
        summary.allowlist_path.as_deref(),
        Some(".devmap/suppressions.toml")
    );
    let items = summary.suppressed_items.expect("asked to list them");
    assert_eq!(items.len(), summary.suppressed_count);
    let on_load = items
        .iter()
        .find(|item| item.symbol_name.as_deref() == Some("on_load"))
        .expect("on_load is listed");
    assert_eq!(on_load.source, SuppressionSource::Inline, "inline wins");
    assert_eq!(on_load.reason, "called by the host");
    assert_eq!(on_load.source_location.as_deref(), Some("hooks.py:3"));
    let right = items
        .iter()
        .find(|item| item.symbol_name.as_deref() == Some("right_copy"))
        .expect("right_copy is listed");
    assert_eq!(right.source, SuppressionSource::Allowlist);
    assert_eq!(
        right.source_location.as_deref(),
        Some(".devmap/suppressions.toml#2")
    );

    let clones = engine
        .clones_suppressed(
            4000,
            &CloneQueryOptions {
                min_nodes: 1,
                ..CloneQueryOptions::default()
            },
            &LIST,
        )
        .unwrap();
    assert_eq!(clones.groups.total, 0, "{:?}", clones.groups.items);
    let summary = clones.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 1);
    let item = &summary.suppressed_items.expect("asked to list them")[0];
    assert_eq!(item.kind, SuppressionKind::Clone);
    assert_eq!(item.symbol_name.as_deref(), Some("left_copy"));
    assert!(item
        .signature
        .as_deref()
        .is_some_and(|s| s.starts_with('#')));

    let bloat = engine
        .bloat_suppressed(4000, None, None, None, false, &APPLY)
        .unwrap();
    assert!(
        bloat.oversized_symbols.items.is_empty(),
        "{:?}",
        bloat.oversized_symbols.items
    );
    assert_eq!(bloat.oversized_symbols.total, 0);
    let summary = bloat.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 1);
    assert_eq!(summary.suppressed_items, None, "not asked to list them");

    let diagnostics = engine
        .diagnostics_suppressed(
            8000,
            &DiagnosticsOptions {
                min_nodes: 1,
                ..NO_CHURN
            },
            &APPLY,
        )
        .unwrap();
    assert_eq!(diagnostics.dead.total, dead.total);
    assert!(diagnostics.dead.suppressions.is_some());
    assert_eq!(diagnostics.clones.groups.total, 0);
    assert_eq!(
        diagnostics
            .clones
            .suppressions
            .as_ref()
            .map(|s| s.suppressed_count),
        Some(1)
    );
    assert!(
        !diagnostics.unwired.paths.contains(&"hooks.py".to_string())
            && !diagnostics.unwired.paths.contains(&"other.py".to_string()),
        "{:?}",
        diagnostics.unwired.paths
    );
    let unsuppressed_diagnostics = engine.diagnostics(8000, &[], false).unwrap();
    let unwired_summary = diagnostics.unwired.suppressions.expect("asked for");
    assert_eq!(unwired_summary.suppressed_count, 2);
    assert_eq!(
        diagnostics.unwired.total + unwired_summary.suppressed_count,
        unsuppressed_diagnostics.unwired.total
    );
}

/// Must-fix (c). Suppression runs over the population, before the budget.
/// Filtering the budgeted page instead returns a page of whatever survived
/// among its first rows (here: nothing) under a `total` that still counts the
/// hidden ones.
#[test]
fn a_page_is_refilled_after_suppression_and_total_counts_what_is_left() {
    let mut source = String::new();
    for index in 0..10 {
        source.push_str(&format!(
            "# devmap: allow(dead, reason=\"generated stub {index}\")\n\
             def a_stub_{index:02}():\n    return {index}\n\n"
        ));
    }
    for name in ["keep_a", "keep_b", "keep_c"] {
        source.push_str(&format!("def {name}():\n    return 0\n\n"));
    }
    let store = Store::open_in_memory().unwrap();
    save(&store, &[("app.py", APP), ("stubs.py", &source)]);
    let engine = StoreQueryEngine::new(&store);

    // Room for two rows.
    let budget = 70;
    let plain = engine.dead_symbols(budget).unwrap();
    assert_eq!(plain.total, 13);
    assert_eq!(plain.shown, 2);
    assert!(
        plain
            .items
            .iter()
            .all(|row| row.symbol_name.starts_with("a_stub_")),
        "the fixture puts waived rows on the first page: {:?}",
        plain.items
    );

    let page = engine
        .dead_symbols_suppressed(budget, &NO_FILTER, &APPLY)
        .unwrap();
    assert_eq!(page.shown, 2, "the page is full: {:?}", page.items);
    assert!(
        page.items
            .iter()
            .all(|row| row.symbol_name.starts_with("keep_")),
        "{:?}",
        page.items
    );
    assert_eq!(page.total, 3, "total counts the rows left");
    assert_eq!(page.hidden, 1);
    assert!(page.truncated);
    let summary = page.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 10);
    assert_eq!(
        page.total as usize + summary.suppressed_count,
        plain.total as usize,
        "both counts are over the population the unsuppressed query reports"
    );
    assert_eq!(summary.incomplete, None);

    // A budget that shows everything agrees.
    let all = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &APPLY)
        .unwrap();
    assert_eq!(all.total, 3);
    assert_eq!(all.shown, 3);
    assert!(!all.truncated);
}

/// Must-fix (d). "Matched nothing in this query" is "matches nothing" only
/// when the query looked at everything. A narrowed audit that listed the
/// rule for `elsewhere.py` as unmatched would have its reader delete a rule
/// that is doing its job.
#[test]
fn a_narrowed_scan_does_not_call_a_rule_unmatched() {
    let allow = "\
[[suppressions]]
kind = \"dead\"
path = \"elsewhere.py\"
symbol = \"still_dead\"
reason = \"matches a finding outside src/\"

[[suppressions]]
kind = \"dead\"
path = \"src/a.py\"
symbol = \"long_gone\"
reason = \"the function was deleted\"

[[suppressions]]
kind = \"dead\"
path = \"src/a.py\"
symbol = \"lapsed\"
reason = \"temporary\"
expires = \"2020-01-01\"
";
    let (_guard, _root, store) = repo(
        "narrowed",
        &[
            ("app.py", APP),
            ("src/a.py", "def lapsed():\n    return 1\n"),
            ("elsewhere.py", "def still_dead():\n    return 2\n"),
            (".devmap/suppressions.toml", allow),
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    let paths = ["src".to_string()];
    let filter = NameQueryFilter::new(&paths, &[], &[]).unwrap();
    let narrowed = engine
        .dead_symbols_suppressed(
            4000,
            &DeadQueryOptions {
                filter: filter.as_ref(),
                ..NO_FILTER
            },
            &AUDIT,
        )
        .unwrap();
    let summary = narrowed.suppressions.expect("asked for");
    let stale = summary.stale_suppressions.expect("audit asked for");
    assert_eq!(
        stale
            .iter()
            .map(|s| (s.symbol.as_deref(), s.stale_reason))
            .collect::<Vec<_>>(),
        [(Some("lapsed"), StaleReason::Expired)],
        "a narrowed scan lists what expired and nothing it merely did not see"
    );
    assert!(
        summary
            .unmatched_not_evaluated
            .as_deref()
            .is_some_and(|reason| reason.contains("narrowed")),
        "{:?}",
        summary.unmatched_not_evaluated
    );
    assert_eq!(
        names(&narrowed.items, |row| &row.symbol_name),
        ["lapsed"],
        "an expired rule hides nothing"
    );

    let whole = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &AUDIT)
        .unwrap();
    let summary = whole.suppressions.expect("asked for");
    assert_eq!(summary.unmatched_not_evaluated, None);
    let mut stale: Vec<_> = summary
        .stale_suppressions
        .expect("audit asked for")
        .iter()
        .map(|s| (s.symbol.clone().unwrap_or_default(), s.stale_reason))
        .collect();
    stale.sort();
    assert_eq!(
        stale,
        [
            ("lapsed".to_string(), StaleReason::Expired),
            ("long_gone".to_string(), StaleReason::Unmatched),
        ],
        "the whole scan can vouch for unmatched, and the rule that matched is not stale"
    );

    // A confidence floor narrows too.
    let floored = engine
        .dead_symbols_suppressed(
            4000,
            &DeadQueryOptions {
                min_confidence: 0.99,
                ..NO_FILTER
            },
            &AUDIT,
        )
        .unwrap();
    assert!(floored
        .suppressions
        .expect("asked for")
        .unmatched_not_evaluated
        .is_some());
}

/// Must-fix (d), for the two queries whose default leaves findings out: the
/// default `clones` skips tests and blocks, and a `bloat` with a path or a
/// threshold is narrowed.
#[test]
fn clones_and_bloat_vouch_for_unmatched_only_over_their_whole_population() {
    let source = format!(
        "# devmap: allow(clone, reason=\"kept in step by hand\")\n{}\n\
         # devmap: allow(clone, reason=\"the other copy was deleted\")\n\
         def lonely(a, b):\n    return a + b\n\n\
         # devmap: allow(bloat, reason=\"was large once\")\n\
         def small():\n    return 1\n\n{}",
        clone_body("left_copy"),
        big_function("big_dispatch"),
    );
    let other = format!("{}\n", clone_body("right_copy"));
    let store = Store::open_in_memory().unwrap();
    save(
        &store,
        &[("app.py", APP), ("a.py", &source), ("b.py", &other)],
    );
    let engine = StoreQueryEngine::new(&store);

    let default_clones = engine
        .clones_suppressed(4000, &CloneQueryOptions::default(), &AUDIT)
        .unwrap();
    let summary = default_clones.suppressions.expect("asked for");
    assert_eq!(summary.stale_suppressions, Some(Vec::new()));
    assert!(summary.unmatched_not_evaluated.is_some());

    let whole_clones = engine
        .clones_suppressed(
            4000,
            &CloneQueryOptions {
                include_tests: true,
                granularity: devmap_analyze::CloneGranularity::All,
                ..CloneQueryOptions::default()
            },
            &AUDIT,
        )
        .unwrap();
    let summary = whole_clones.suppressions.expect("asked for");
    assert_eq!(summary.unmatched_not_evaluated, None);
    assert_eq!(summary.suppressed_count, 1);
    let stale = summary.stale_suppressions.expect("audit asked for");
    assert_eq!(
        stale
            .iter()
            .map(|s| (s.kind, s.symbol.as_deref(), s.stale_reason))
            .collect::<Vec<_>>(),
        [(
            SuppressionKind::Clone,
            Some("lonely"),
            StaleReason::Unmatched
        )],
        "only clone directives, and only the one no group answers to"
    );

    let narrowed_bloat = engine
        .bloat_suppressed(4000, None, None, Some("a.py"), true, &AUDIT)
        .unwrap();
    let summary = narrowed_bloat.suppressions.expect("asked for");
    assert_eq!(summary.stale_suppressions, Some(Vec::new()));
    assert!(summary.unmatched_not_evaluated.is_some());

    let whole_bloat = engine
        .bloat_suppressed(4000, None, None, None, true, &AUDIT)
        .unwrap();
    let summary = whole_bloat.suppressions.expect("asked for");
    assert_eq!(summary.unmatched_not_evaluated, None);
    assert_eq!(
        summary
            .stale_suppressions
            .expect("audit asked for")
            .iter()
            .map(|s| (s.kind, s.symbol.as_deref(), s.stale_reason))
            .collect::<Vec<_>>(),
        [(
            SuppressionKind::Bloat,
            Some("small"),
            StaleReason::Unmatched
        )]
    );
}

/// Must-fix (d), the other half: a waiver that does hide a finding is never
/// `unmatched`, however many other waivers hide the same finding. Only the
/// first hit used to be marked: the permanent rule beside an expiring
/// directive, and the directive on a group's second copy, were reported as
/// matching nothing, and deleting them on that word brought the finding back.
#[test]
fn a_whole_scan_calls_no_waiver_unmatched_while_it_hides_a_finding() {
    let hooks = format!(
        "# devmap: allow(unwired, reason=\"loaded by path\")\n\n\
         # devmap: allow(dead, reason=\"until the host migrates\", expires=\"2999-12-31\")\n\
         def on_load():\n    return 2\n\n\
         # devmap: allow(dead, reason=\"kept for the copy check\")\n\
         # devmap: allow(clone, reason=\"kept in step by hand\")\n{}",
        clone_body("left_copy"),
    );
    let other = format!(
        "# devmap: allow(unwired, reason=\"loaded by path too\")\n\n\
         # devmap: allow(dead, reason=\"kept for the copy check\")\n\
         # devmap: allow(clone, reason=\"the other copy says so too\")\n{}",
        clone_body("right_copy"),
    );
    let allow = "\
[[suppressions]]
kind = \"dead\"
path = \"hooks.py\"
symbol = \"on_load\"
reason = \"permanent: the host calls it by name\"

[[suppressions]]
kind = \"unwired\"
path = \"hooks.py\"
reason = \"permanent: loaded by path\"
";
    let (_guard, _root, store) = repo(
        "overlap",
        &[
            ("app.py", APP),
            ("hooks.py", &hooks),
            ("other.py", &other),
            (".devmap/suppressions.toml", allow),
        ],
    );
    let engine = StoreQueryEngine::new(&store);

    let dead = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &AUDIT)
        .unwrap();
    let summary = dead.suppressions.expect("asked for");
    assert_eq!(summary.unmatched_not_evaluated, None, "a whole scan");
    assert_eq!(summary.suppressed_by_kind[&SuppressionKind::Dead], 3);
    assert_eq!(summary.suppressed_by_kind[&SuppressionKind::Unwired], 2);
    assert_eq!(
        summary.stale_suppressions,
        Some(Vec::new()),
        "the inline directive and the rule both hide on_load, and hooks.py"
    );

    let clones = engine
        .clones_suppressed(
            4000,
            &CloneQueryOptions {
                include_tests: true,
                granularity: devmap_analyze::CloneGranularity::All,
                ..CloneQueryOptions::default()
            },
            &AUDIT,
        )
        .unwrap();
    assert_eq!(clones.groups.total, 0, "{:?}", clones.groups.items);
    let summary = clones.suppressions.expect("asked for");
    assert_eq!(summary.unmatched_not_evaluated, None, "a whole scan");
    assert_eq!(summary.suppressed_count, 1);
    assert_eq!(
        summary.stale_suppressions,
        Some(Vec::new()),
        "both copies carry a directive and the one group answers to both"
    );
}

/// A directive names one declaration. Two methods of different classes share
/// a short name; waiving one must leave the other reported. Also must-fix (h)
/// end to end: these directives sit above indented methods.
#[test]
fn a_directive_on_one_method_does_not_hide_its_namesake() {
    let source = "\
class Foo:
    # devmap: allow(dead, reason=\"called through the plugin table\")
    def handle(self):
        return 1


class Baz:
    def handle(self):
        return 2
";
    let store = Store::open_in_memory().unwrap();
    save(&store, &[("app.py", APP), ("plugins.py", source)]);
    let engine = StoreQueryEngine::new(&store);

    let plain = engine.dead_symbols(4000).unwrap();
    let handles: Vec<_> = plain
        .items
        .iter()
        .filter(|row| row.symbol_name.ends_with("handle"))
        .map(|row| row.symbol_name.clone())
        .collect();
    assert_eq!(handles.len(), 2, "both methods are dead: {:?}", plain.items);

    let suppressed = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &LIST)
        .unwrap();
    let left: Vec<_> = suppressed
        .items
        .iter()
        .filter(|row| row.symbol_name.ends_with("handle"))
        .map(|row| row.symbol_name.clone())
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].contains("Baz"), "{left:?}");
    let summary = suppressed.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 1);
    let items = summary.suppressed_items.expect("asked to list them");
    assert!(
        items[0]
            .symbol_name
            .as_deref()
            .is_some_and(|name| name.contains("Foo")),
        "{items:?}"
    );
    assert_eq!(items[0].source_location.as_deref(), Some("plugins.py:2"));
}

/// An expired directive is a finding again, and a malformed one never was a
/// suppression.
#[test]
fn an_expired_or_malformed_directive_hides_nothing() {
    let source = "\
# devmap: allow(dead, reason=\"until the migration lands\", expires=\"2020-01-01\")
def lapsed():
    return 1

# devmap: allow(dead)
def no_reason():
    return 2

# devmap: allow(dead, reason=\"kept\", expires=\"2999-01-01\")
def kept():
    return 3
";
    let store = Store::open_in_memory().unwrap();
    save(&store, &[("app.py", APP), ("jobs.py", source)]);
    let engine = StoreQueryEngine::new(&store);
    let report = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &AUDIT)
        .unwrap();
    assert_eq!(
        names(&report.items, |row| &row.symbol_name),
        ["lapsed", "no_reason"]
    );
    let summary = report.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 1);
    assert_eq!(
        summary
            .stale_suppressions
            .expect("audit asked for")
            .iter()
            .map(|s| (s.symbol.as_deref(), s.stale_reason, s.expires.as_deref()))
            .collect::<Vec<_>>(),
        [(Some("lapsed"), StaleReason::Expired, Some("2020-01-01"))]
    );
}

/// An allowlist nobody asked to read cannot break a query, and one somebody
/// asked to read cannot be silently skipped.
#[test]
fn an_unusable_allowlist_matters_exactly_when_it_is_asked_for() {
    let (_guard, root, store) = repo(
        "unusable",
        &[
            ("app.py", APP),
            ("jobs.py", "def unused():\n    return 1\n"),
            (
                ".devmap/suppressions.toml",
                "[[suppressions]]\nkind = \"dead\"\n",
            ),
            (
                "custom/allow.toml",
                "[[suppressions]]\nkind = \"dead\"\npath = \"jobs.py\"\nreason = \"listed\"\n",
            ),
        ],
    );
    let engine = StoreQueryEngine::new(&store);
    assert_eq!(
        names(&engine.dead_symbols(4000).unwrap().items, |r| &r
            .symbol_name),
        ["unused"]
    );
    engine.clones(4000, None, 1, None).unwrap();
    engine.bloat(4000, None, None, None, false).unwrap();
    engine.diagnostics(4000, &[], false).unwrap();

    let error = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &APPLY)
        .unwrap_err();
    assert!(error.is::<InvalidParameter>(), "{error:?}");
    assert!(
        error.to_string().contains(".devmap/suppressions.toml"),
        "{error}"
    );
    for refused in [
        engine
            .clones_suppressed(4000, &CloneQueryOptions::default(), &APPLY)
            .map(drop),
        engine
            .bloat_suppressed(4000, None, None, None, false, &APPLY)
            .map(drop),
        engine
            .diagnostics_suppressed(4000, &NO_CHURN, &APPLY)
            .map(drop),
    ] {
        assert!(refused.unwrap_err().is::<InvalidParameter>());
    }

    // An explicit path is read instead of the discovered one, and implies
    // the request to apply it.
    let explicit = SuppressionOptions {
        suppressions_path: Some("custom/allow.toml"),
        ..SuppressionOptions::default()
    };
    let report = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &explicit)
        .unwrap();
    assert!(report.items.is_empty(), "{:?}", report.items);
    let summary = report.suppressions.expect("asked for");
    assert_eq!(summary.allowlist_path.as_deref(), Some("custom/allow.toml"));

    for (path, expected) in [
        ("../outside.toml", "'..'"),
        ("custom/missing.toml", "could not be read"),
    ] {
        let options = SuppressionOptions {
            suppressions_path: Some(path),
            ..SuppressionOptions::default()
        };
        let error = engine
            .dead_symbols_suppressed(4000, &NO_FILTER, &options)
            .unwrap_err();
        assert!(error.is::<InvalidParameter>(), "{path}: {error:?}");
        assert!(error.to_string().contains(expected), "{path}: {error}");
    }
    #[cfg(unix)]
    {
        let outside = root.parent().unwrap().join("outside.toml");
        std::fs::write(&outside, "").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("custom/link.toml")).unwrap();
        let options = SuppressionOptions {
            suppressions_path: Some("custom/link.toml"),
            ..SuppressionOptions::default()
        };
        let error = engine
            .dead_symbols_suppressed(4000, &NO_FILTER, &options)
            .unwrap_err();
        assert!(error.is::<InvalidParameter>(), "{error:?}");
    }
}

/// Must-fix (f), the ordinary case: each query pairs its rows with the
/// directives of the generation the rows are from, so a rebuild that removes
/// a directive brings its finding back on the next query.
#[test]
fn a_rebuild_that_removes_a_directive_brings_the_finding_back() {
    let with = "# devmap: allow(dead, reason=\"host hook\")\ndef on_load():\n    return 1\n";
    let without = "def on_load():\n    return 1\n";
    let store = Store::open_in_memory().unwrap();
    let first = save(&store, &[("app.py", APP), ("hooks.py", with)]);
    let engine = StoreQueryEngine::new(&store);
    let hidden = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &APPLY)
        .unwrap();
    assert!(hidden.items.is_empty(), "{:?}", hidden.items);

    let second = save(&store, &[("app.py", APP), ("hooks.py", without)]);
    assert_ne!(first, second);
    let shown = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &APPLY)
        .unwrap();
    assert_eq!(names(&shown.items, |row| &row.symbol_name), ["on_load"]);
    assert_eq!(shown.suppressions.expect("asked for").suppressed_count, 0);
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Must-fix (e). A stacked query answers about the worktree, so the waivers
/// it honours are the worktree's: a directive added in the lane hides its
/// row, a directive deleted in the lane stops hiding one, and the allowlist
/// is the lane's file. Reading the base store's directives instead gets all
/// three backwards.
#[test]
fn a_stacked_query_honours_the_worktrees_directives_and_allowlist() {
    let guard = TempDirGuard::new("stacked");
    let main = guard.0.join("main");
    let lane = guard.0.join("lane");
    std::fs::create_dir_all(&main).unwrap();
    run_git(&main, &["init", "-b", "main"]);
    run_git(&main, &["config", "user.email", "test@example.com"]);
    run_git(&main, &["config", "user.name", "Test"]);

    let waived_in_base =
        "# devmap: allow(dead, reason=\"host hook\")\ndef base_waived():\n    return 1\n";
    let files: [(&str, &str); 4] = [
        ("app.py", APP),
        ("a.py", "def lane_waived():\n    return 1\n"),
        ("b.py", waived_in_base),
        ("c.py", "def listed_in_lane():\n    return 3\n"),
    ];
    for (rel, content) in &files {
        write(&main, rel, content);
    }
    run_git(&main, &["add", "."]);
    run_git(&main, &["commit", "-m", "init"]);
    let head = run_git(&main, &["rev-parse", "HEAD"]);
    run_git(
        &main,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );

    let db = devmap_extract::paths::store_path(&main);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    {
        let store = Store::open(&db).unwrap();
        store.bind_repo_root(&main.canonicalize().unwrap()).unwrap();
        let extractions: Vec<_> = files
            .iter()
            .map(|(rel, src)| extract_file(rel, src))
            .collect();
        let mut resolver = Resolver::new();
        resolver.index_extractions(&extractions);
        let resolution = resolver.resolve_all(&extractions).unwrap();
        let analysis = analyze(&extractions, &resolution);
        store
            .save_generation_with_metadata(
                &extractions,
                &resolution,
                &analysis,
                GenerationWriteOpts::default(),
                &head,
            )
            .unwrap();
    }
    provision_stacked_worktree(&main, &lane).unwrap();

    let dead_names = |engine: &StoreQueryEngine<'_>| {
        let report = engine
            .dead_symbols_suppressed(4000, &NO_FILTER, &APPLY)
            .unwrap();
        let summary = report.suppressions.clone().expect("asked for");
        (names(&report.items, |row| &row.symbol_name), summary)
    };

    // The base, and a clean lane over it, honour the base's one directive.
    let base_store = Store::open(&db).unwrap();
    let (base_names, base_summary) = dead_names(&StoreQueryEngine::new(&base_store));
    assert_eq!(base_names, ["lane_waived", "listed_in_lane"]);
    assert_eq!(base_summary.suppressed_count, 1);
    let mut stacked = StackedStore::open(&lane).unwrap();
    let (clean_names, _) =
        dead_names(&StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked)));
    assert_eq!(clean_names, base_names);

    // In the lane: waive a.py's function, un-waive b.py's, list c.py's.
    write(
        &lane,
        "a.py",
        "# devmap: allow(dead, reason=\"waived in the lane\")\ndef lane_waived():\n    return 1\n",
    );
    write(&lane, "b.py", "def base_waived():\n    return 1\n");
    write(
        &lane,
        ".devmap/suppressions.toml",
        "[[suppressions]]\nkind = \"dead\"\npath = \"c.py\"\nreason = \"listed in the lane\"\n",
    );
    stacked.sync_worktree().unwrap();
    assert!(stacked.has_delta_changes());

    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));
    let report = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &LIST)
        .unwrap();
    assert_eq!(
        names(&report.items, |row| &row.symbol_name),
        ["base_waived"],
        "the lane removed that directive, and added the other two waivers"
    );
    let summary = report.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 2);
    let mut reasons: Vec<_> = summary
        .suppressed_items
        .expect("asked to list them")
        .iter()
        .map(|item| {
            (
                item.symbol_name.clone().unwrap_or_default(),
                item.reason.clone(),
            )
        })
        .collect();
    reasons.sort();
    assert_eq!(
        reasons,
        [
            ("lane_waived".to_string(), "waived in the lane".to_string()),
            (
                "listed_in_lane".to_string(),
                "listed in the lane".to_string()
            ),
        ]
    );

    // Diagnostics is the same composition and reads the same overlay.
    let diagnostics = engine
        .diagnostics_suppressed(8000, &NO_CHURN, &APPLY)
        .unwrap();
    assert_eq!(
        names(&diagnostics.dead.items, |row| &row.symbol_name),
        ["base_waived"]
    );

    // Unsuppressed, the stacked query still reports all three.
    let plain = engine.dead_symbols(4000).unwrap();
    assert_eq!(
        names(&plain.items, |row| &row.symbol_name),
        ["base_waived", "lane_waived", "listed_in_lane"]
    );
    assert!(plain.suppressions.is_none());

    // And the base store, which the lane did not change, answers as before.
    let (after_names, _) = dead_names(&StoreQueryEngine::new(&base_store));
    assert_eq!(after_names, base_names);
}
