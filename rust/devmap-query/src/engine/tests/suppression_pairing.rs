//! A suppression is paired with the findings it was written about, and a
//! query that could not look at everything says so.
//!
//! These need what only an in-crate test has: the store's generation-read
//! pause, to land a write in the middle of a query, and the scan cap as a
//! parameter, to reach it with a dozen rows.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use super::{CloneQueryOptions, DeadQueryOptions, StoreQueryEngine};
use crate::suppressions::{AllowlistConfig, StaleReason, SuppressionOptions};
use devmap_extract::extract_file;
use devmap_extract::model::SuppressionKind;
use devmap_resolve::Resolver;

const APP: &str =
    "def main_entry():\n    return 1\n\nif __name__ == \"__main__\":\n    main_entry()\n";

const NO_FILTER: DeadQueryOptions<'static> = DeadQueryOptions {
    filter: None,
    min_confidence: 0.0,
    since: None,
    delta: false,
};

const AUDIT: SuppressionOptions<'static> = SuppressionOptions {
    apply: true,
    suppressions_path: None,
    include_suppressed: false,
    audit_suppressions: true,
};

fn save(store: &devmap_store::Store, files: &[(&str, &str)]) -> u32 {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation(&extractions, &resolution, &analysis)
        .unwrap()
}

fn fixture(tag: &str) -> (PathBuf, PathBuf, devmap_store::Store) {
    let dir = std::env::temp_dir().join(format!(
        "devmap-suppression-pairing-{tag}-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("index.sqlite");
    let store = devmap_store::Store::open(&db_path).unwrap();
    (dir, db_path, store)
}

/// Must-fix (c) and (d), at the cap. Rows the scan did not read are not
/// known to be suppressed, so they stay counted as findings; and a rule that
/// matched none of the rows read may match one that was not.
#[test]
fn a_capped_scan_says_its_counts_are_bounds_and_calls_no_rule_unmatched() {
    let mut source = String::new();
    for index in 0..4 {
        source.push_str(&format!(
            "# devmap: allow(dead, reason=\"stub {index}\")\n\
             def a_stub_{index}():\n    return {index}\n\n"
        ));
    }
    for index in 0..4 {
        source.push_str(&format!("def keep_{index}():\n    return {index}\n\n"));
    }
    // Sorts last: the capped scan never reads its row.
    source
        .push_str("# devmap: allow(dead, reason=\"past the cap\")\ndef z_last():\n    return 9\n");
    let store = devmap_store::Store::open_in_memory().unwrap();
    save(&store, &[("app.py", APP), ("stubs.py", &source)]);
    let engine = StoreQueryEngine::new(&store);
    let population = engine.dead_symbols(4000).unwrap().total as usize;
    assert_eq!(population, 9);

    // Room for two rows, under a cap of six rows read.
    let capped = engine
        .dead_symbols_suppressed_within(70, &NO_FILTER, &AUDIT, 6)
        .unwrap();
    let summary = capped.suppressions.clone().expect("asked for");
    assert_eq!(
        summary.suppressed_count, 4,
        "the four stubs among six rows read"
    );
    assert_eq!(
        capped.total as usize + summary.suppressed_count,
        population,
        "unread rows are findings until something says otherwise"
    );
    assert!(
        summary
            .incomplete
            .as_deref()
            .is_some_and(|why| why.contains("first 6 of 9") && why.contains("lower bound")),
        "{:?}",
        summary.incomplete
    );
    assert!(
        summary
            .unmatched_not_evaluated
            .as_deref()
            .is_some_and(|why| why.contains("scan cap")),
        "{:?}",
        summary.unmatched_not_evaluated
    );
    assert_eq!(
        summary.stale_suppressions,
        Some(Vec::new()),
        "z_last's directive matched no row read, and is not stale"
    );
    assert_eq!(
        capped.shown, 2,
        "the rows read and kept: {:?}",
        capped.items
    );
    assert!(capped.truncated, "three unread rows are not shown");

    // Uncapped, the same directive matches and nothing is stale.
    let whole = engine
        .dead_symbols_suppressed(4000, &NO_FILTER, &AUDIT)
        .unwrap();
    let summary = whole.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 5);
    assert_eq!(summary.incomplete, None);
    assert_eq!(summary.unmatched_not_evaluated, None);
    assert_eq!(summary.stale_suppressions, Some(Vec::new()));
    assert_eq!(whole.total, 4);
}

/// Must-fix (f), at the store: directives are read from the generation asked
/// for, a retained older one included, and a generation that is gone is not
/// "no directives".
#[test]
fn directives_are_read_from_the_generation_asked_for() {
    let with = "# devmap: allow(dead, reason=\"host hook\")\ndef on_load():\n    return 1\n";
    let without = "def on_load():\n    return 1\n";
    let store = devmap_store::Store::open_in_memory().unwrap();
    let first = save(&store, &[("app.py", APP), ("hooks.py", with)]);
    let second = save(&store, &[("app.py", APP), ("hooks.py", without)]);
    let engine = StoreQueryEngine::new(&store);
    let view = engine.view();

    for paths in [
        None,
        Some(vec!["hooks.py".to_string(), "app.py".to_string()]),
    ] {
        let old = view
            .inline_suppressions(first, paths.as_deref(), &engine.cancel)
            .unwrap()
            .expect("the first generation is retained");
        assert_eq!(old.len(), 1, "{old:?}");
        assert_eq!(old[0].kind, SuppressionKind::Dead);
        assert_eq!(old[0].file_path, "hooks.py");
        assert_eq!(old[0].symbol_name.as_deref(), Some("on_load"));
        let new = view
            .inline_suppressions(second, paths.as_deref(), &engine.cancel)
            .unwrap()
            .expect("the second generation is the latest");
        assert!(new.is_empty(), "{new:?}");
        assert_eq!(
            view.inline_suppressions(second + 40, paths.as_deref(), &engine.cancel)
                .unwrap(),
            None,
            "a generation that is not there is not an empty list"
        );
    }

    // Findings read from "the latest" are paired only with the latest.
    let stale_pairing = engine
        .suppression_matcher(AllowlistConfig::default(), first, None, true)
        .unwrap()
        .expect_err("the latest is no longer the first generation");
    assert!(
        stale_pairing.contains("nothing was hidden"),
        "{stale_pairing}"
    );
    let gone = engine
        .suppression_matcher(AllowlistConfig::default(), second + 40, None, false)
        .unwrap()
        .expect_err("no such generation");
    assert!(gone.contains("left the index"), "{gone}");
    assert!(engine
        .suppression_matcher(AllowlistConfig::default(), second, None, true)
        .unwrap()
        .is_ok());
}

thread_local! {
    static PAUSE_FIRES: Cell<u32> = const { Cell::new(0) };
    static STORE_PATH: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

struct PauseInstall;

impl Drop for PauseInstall {
    fn drop(&mut self) {
        devmap_store::db::set_generation_read_pause(None);
        STORE_PATH.with(|slot| *slot.borrow_mut() = None);
    }
}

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

/// Fires inside a generation-pinned read, on the reading thread: a second
/// connection commits a generation in which the clone is no longer waived.
fn land_a_generation_without_the_directive() {
    let fires = PAUSE_FIRES.with(|fires| {
        fires.set(fires.get() + 1);
        fires.get()
    });
    if fires > 1 {
        return;
    }
    let path = STORE_PATH
        .with(|slot| slot.borrow().clone())
        .expect("the pause fired without a database to write");
    let writer = devmap_store::Store::open(&path).expect("a second connection opens the store");
    let left = clone_body("left_copy");
    let right = clone_body("right_copy");
    save(
        &writer,
        &[("app.py", APP), ("a.py", &left), ("b.py", &right)],
    );
}

/// Must-fix (f), mid-query. `clones` reads its candidates from the latest
/// generation. A build that lands before its directives are read would have
/// them come from a different generation than the groups: here the directive
/// is in the first generation and gone from the second. The query notices
/// the index moved, hides nothing and says why, instead of hiding a group on
/// the word of code that is no longer there.
#[test]
fn a_build_landing_mid_query_hides_nothing_and_says_so() {
    let (dir, db_path, store) = fixture("mid-query");
    let waived = format!(
        "# devmap: allow(clone, reason=\"kept in step by hand\")\n{}",
        clone_body("left_copy")
    );
    let right = clone_body("right_copy");
    save(
        &store,
        &[("app.py", APP), ("a.py", &waived), ("b.py", &right)],
    );
    let engine = StoreQueryEngine::new(&store);
    let apply = SuppressionOptions {
        apply: true,
        ..SuppressionOptions::default()
    };

    let quiet = engine
        .clones_suppressed(4000, &CloneQueryOptions::default(), &apply)
        .unwrap();
    assert_eq!(quiet.groups.total, 0, "undisturbed, the group is hidden");
    assert_eq!(quiet.suppressions.expect("asked for").suppressed_count, 1);

    STORE_PATH.with(|slot| *slot.borrow_mut() = Some(db_path));
    PAUSE_FIRES.with(|fires| fires.set(0));
    let _uninstall = PauseInstall;
    devmap_store::db::set_generation_read_pause(Some(land_a_generation_without_the_directive));
    let raced = engine
        .clones_suppressed(4000, &CloneQueryOptions::default(), &apply)
        .unwrap();
    devmap_store::db::set_generation_read_pause(None);
    assert!(
        PAUSE_FIRES.with(Cell::get) >= 1,
        "the directive read is generation-pinned, so the pause fired inside it"
    );
    assert_eq!(raced.groups.total, 1, "nothing was hidden");
    let summary = raced.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 0);
    assert!(
        summary
            .incomplete
            .as_deref()
            .is_some_and(|why| why.contains("nothing was hidden")),
        "{:?}",
        summary.incomplete
    );

    // The next query reads the new generation, which waives nothing.
    let after = engine
        .clones_suppressed(4000, &CloneQueryOptions::default(), &AUDIT)
        .unwrap();
    assert_eq!(after.groups.total, 1);
    let summary = after.suppressions.expect("asked for");
    assert_eq!(summary.suppressed_count, 0);
    assert_eq!(summary.incomplete, None);
    assert!(summary
        .stale_suppressions
        .is_some_and(|stale| stale.iter().all(|s| s.stale_reason == StaleReason::Expired)));
    let _ = std::fs::remove_dir_all(dir);
}
