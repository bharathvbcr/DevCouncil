//! `impact` reports the unresolved call sites that name its target.
//!
//! An edge walk answers "who calls this?" from edges, and a caller the resolver
//! could not bind is not an edge. It is in the ledger, by name, with the reason
//! it was not bound — and no query read it. Three user reports on one day were
//! this shape: scholarlm's `recordReplayEvent` and `replayEventsAfter`, reached
//! through `job` from an untyped return, and BINN's figure scripts, reached
//! through a module loaded by file path. Each time the agent was shown a subset
//! of the callers with nothing saying so, and found the rest with `rg`.
//!
//! These tests pin that the candidates are reported, that they are bounded,
//! that they stay in the target's language, and that `walk_incomplete` says
//! the edge list is not the whole answer when they exist.

use devmap_extract::extract_file;
use devmap_query::{Request, StoreQueryEngine, MAX_NAMESAKE_SITES_PER_NAME};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn store_of(files: &[(&str, String)]) -> Store {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
    store
}

fn req(target: &str) -> Request<String> {
    Request {
        query: target.to_string(),
        token_budget: 8_000,
        min_confidence: 0.0,
        max_depth: 3,
    }
}

const LEDGER: &str = "class Ledger:\n    def settle(self):\n        return 1\n\n\ndef make():\n    return Ledger()\n";
/// A caller the resolver binds: the receiver is constructed in scope.
const TYPED: &str =
    "from ledger import Ledger\n\n\ndef typed():\n    book = Ledger()\n    return book.settle()\n";
/// A caller it cannot: the receiver is a parameter with no annotation.
const UNTYPED: &str = "def untyped(book):\n    return book.settle()\n";

#[test]
fn an_untyped_caller_is_reported_beside_the_edges() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("typed.py", TYPED.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let answer = engine.impact(req("Ledger.settle")).unwrap();

    assert!(
        answer
            .items
            .iter()
            .any(|edge| edge.source_symbol.ends_with("typed")),
        "the bound caller is an edge: {:?}",
        answer.items
    );
    let namesakes = answer
        .unresolved_namesakes
        .as_ref()
        .expect("a symbol target always states its ledger check");
    assert_eq!(namesakes.names, vec!["settle".to_string()]);
    let sites: Vec<(&str, Option<&str>)> = namesakes
        .sites
        .iter()
        .map(|site| (site.source_symbol.as_str(), site.receiver.as_deref()))
        .collect();
    assert_eq!(sites, vec![("untyped.py::untyped", Some("book"))]);
    assert!(!namesakes.truncated);
    let note = answer.walk_incomplete.as_deref().unwrap_or_default();
    assert!(
        note.contains("1 unresolved call site(s) name settle"),
        "the edge list must not read as the whole answer: {note:?}"
    );
}

/// The blind case at its sharpest: every caller is unresolved, so the walk
/// finds no call edge into the target at all. The ledger still has them.
#[test]
fn a_target_with_no_bound_caller_still_gets_its_candidates() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let answer = engine.impact(req("ledger.py::Ledger.settle")).unwrap();
    assert!(
        !answer
            .items
            .iter()
            .any(|edge| edge.source_symbol.ends_with("untyped")),
        "the premise: the untyped caller is not an edge: {:?}",
        answer.items
    );
    let namesakes = answer
        .unresolved_namesakes
        .expect("named by the query itself");
    assert_eq!(namesakes.sites.len(), 1);
    assert_eq!(namesakes.sites[0].source_file, "untyped.py");
    assert!(answer
        .walk_incomplete
        .as_deref()
        .is_some_and(|note| note.contains("unresolved_namesakes")));
}

#[test]
fn a_checked_absence_is_an_empty_list_and_adds_no_warning() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("typed.py", TYPED.to_string()),
    ]);
    let answer = StoreQueryEngine::new(&store)
        .impact(req("Ledger.settle"))
        .unwrap();
    let namesakes = answer.unresolved_namesakes.expect("checked");
    assert!(namesakes.sites.is_empty() && !namesakes.truncated);
    assert!(
        !answer
            .walk_incomplete
            .as_deref()
            .unwrap_or_default()
            .contains("unresolved_namesakes"),
        "nothing found in the ledger is not a reason to call the answer partial"
    );
}

#[test]
fn another_languages_namesake_is_counted_not_listed() {
    let go = "package pay\n\ntype WorkerA struct{}\nfunc (WorkerA) settle() {}\ntype WorkerB struct{}\nfunc (WorkerB) settle() {}\n\nfunc drain(x any) {\n\tv := load(x)\n\tv.Settle()\n\tv.settle()\n}\n";
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("untyped.py", UNTYPED.to_string()),
        ("pay/drain.go", go.to_string()),
    ]);
    let answer = StoreQueryEngine::new(&store)
        .impact(req("ledger.py::Ledger.settle"))
        .unwrap();
    let namesakes = answer.unresolved_namesakes.unwrap();
    assert_eq!(namesakes.sites.len(), 1, "{:?}", namesakes.sites);
    assert_eq!(namesakes.sites[0].source_file, "untyped.py");
    assert_eq!(namesakes.other_language_sites, 1, "the Go `v.settle()`");
}

#[test]
fn a_generic_name_is_capped_and_says_so() {
    let total = MAX_NAMESAKE_SITES_PER_NAME + 10;
    let names: Vec<String> = (0..total)
        .map(|index| format!("many_{index:03}.py"))
        .collect();
    let bodies: Vec<String> = (0..total)
        .map(|index| format!("def caller_{index}(book):\n    return book.settle()\n"))
        .collect();
    let mut files = vec![
        ("ledger.py", LEDGER.to_string()),
        ("typed.py", TYPED.to_string()),
    ];
    for (name, body) in names.iter().zip(bodies.into_iter()) {
        files.push((name.as_str(), body));
    }
    let store = store_of(&files);
    let answer = StoreQueryEngine::new(&store)
        .impact(req_at("Ledger.settle", 200_000))
        .unwrap();
    let namesakes = answer.unresolved_namesakes.unwrap();
    assert_eq!(namesakes.sites.len(), MAX_NAMESAKE_SITES_PER_NAME);
    assert!(namesakes.truncated);
    assert!(answer
        .walk_incomplete
        .as_deref()
        .is_some_and(|note| note.contains(&format!("at least {MAX_NAMESAKE_SITES_PER_NAME}"))));
}

#[test]
fn a_file_target_checks_the_names_of_its_members() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("typed.py", TYPED.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let answer = StoreQueryEngine::new(&store)
        .impact(req("ledger.py"))
        .unwrap();
    let namesakes = answer
        .unresolved_namesakes
        .expect("a file's impact is its members' impact, callers by name included");
    assert!(
        namesakes.names.contains(&"settle".to_string()),
        "{:?}",
        namesakes.names
    );
    assert!(namesakes
        .sites
        .iter()
        .any(|site| site.source_file == "untyped.py"));
}

#[test]
fn a_file_with_more_members_than_the_name_cap_says_it_did_not_look() {
    let wide: String = (0..devmap_query::MAX_NAMESAKE_NAMES + 3)
        .map(|index| format!("def member_{index}():\n    return {index}\n\n\n"))
        .collect();
    let callers: String = (0..devmap_query::MAX_NAMESAKE_NAMES + 3)
        .map(|index| format!("from wide import member_{index}\n"))
        .chain(std::iter::once("\n\ndef call_all():\n".to_string()))
        .chain(
            (0..devmap_query::MAX_NAMESAKE_NAMES + 3)
                .map(|index| format!("    member_{index}()\n")),
        )
        .collect();
    let store = store_of(&[("wide.py", wide), ("callers.py", callers)]);
    let answer = StoreQueryEngine::new(&store)
        .impact(req("wide.py"))
        .unwrap();
    let namesakes = answer.unresolved_namesakes.as_ref().unwrap();
    assert_eq!(namesakes.names.len(), devmap_query::MAX_NAMESAKE_NAMES);
    assert_eq!(namesakes.names_not_checked, 3);
    assert!(
        answer
            .walk_incomplete
            .as_deref()
            .is_some_and(|note| note.contains("3 more were not looked up")),
        "{:?}",
        answer.walk_incomplete
    );
}

#[test]
fn a_blank_target_checks_nothing() {
    let store = store_of(&[("ledger.py", LEDGER.to_string())]);
    let answer = StoreQueryEngine::new(&store).impact(req("   ")).unwrap();
    assert!(answer.unresolved_namesakes.is_none());
}

#[test]
fn the_banded_answer_carries_the_same_candidates() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("typed.py", TYPED.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let flat = engine.impact(req("Ledger.settle")).unwrap();
    let layered = engine.impact_layered(req("Ledger.settle")).unwrap();
    assert_eq!(
        flat.unresolved_namesakes,
        layered.edges.unresolved_namesakes
    );
}

#[test]
fn a_forward_trace_does_not_read_the_ledger() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let answer = StoreQueryEngine::new(&store)
        .trace(req("untyped.py::untyped"))
        .unwrap();
    assert!(answer.unresolved_namesakes.is_none());
}

#[test]
fn the_wire_form_omits_the_field_only_when_it_was_not_checked() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let wire = serde_json::to_value(engine.impact(req("Ledger.settle")).unwrap()).unwrap();
    assert_eq!(
        wire["unresolved_namesakes"]["sites"][0]["classification"],
        serde_json::json!("uninferred_receiver")
    );
    let trace = serde_json::to_value(engine.trace(req("untyped.py::untyped")).unwrap()).unwrap();
    assert!(
        trace.get("unresolved_namesakes").is_none(),
        "not checked, so not on the wire"
    );
}

fn save(store: &Store, files: &[(&str, String)]) {
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();
}

/// One ledger pass answers every name, each capped on its own: a generic name
/// that fills its cap must not starve, or flag, a rare one read beside it.
#[test]
fn one_read_caps_each_name_separately() {
    let many: String = (0..MAX_NAMESAKE_SITES_PER_NAME + 5)
        .map(|index| format!("def caller_{index}(book):\n    return book.settle()\n\n\n"))
        .collect();
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("many.py", many),
        (
            "rare.py",
            "def rare(book):\n    return book.close()\n".to_string(),
        ),
    ]);
    let generation = store.latest_generation_id().unwrap().unwrap();
    let names = vec![
        "settle".to_string(),
        "close".to_string(),
        "absent".to_string(),
    ];
    let found = store
        .unresolved_sites_naming(generation, &names, MAX_NAMESAKE_SITES_PER_NAME)
        .unwrap()
        .expect("the generation is retained");
    assert_eq!(found["settle"].0.len(), MAX_NAMESAKE_SITES_PER_NAME);
    assert!(found["settle"].1, "the generic name hit its cap");
    assert_eq!(found["close"].0.len(), 1);
    assert!(!found["close"].1, "the rare name was not cut");
    assert!(
        found["absent"].0.is_empty() && !found["absent"].1,
        "a checked absence"
    );
    let files: Vec<&str> = found["settle"]
        .0
        .iter()
        .map(|row| row.source_symbol.as_str())
        .collect();
    let mut sorted = files.clone();
    sorted.sort();
    assert_eq!(
        files, sorted,
        "a capped prefix is the same prefix on every read"
    );
}

/// The ledger is read at the walk's generation. A site that only a later
/// generation holds must not appear in an answer about the earlier one, and a
/// generation that is gone answers None rather than silently reading another.
#[test]
fn the_ledger_is_read_at_the_generation_asked_for() {
    let store = store_of(&[("ledger.py", LEDGER.to_string())]);
    let first = store.latest_generation_id().unwrap().unwrap();
    save(
        &store,
        &[
            ("ledger.py", LEDGER.to_string()),
            ("untyped.py", UNTYPED.to_string()),
        ],
    );
    let second = store.latest_generation_id().unwrap().unwrap();
    assert!(second > first);
    let names = vec!["settle".to_string()];
    let at = |generation| {
        store
            .unresolved_sites_naming(generation, &names, 10)
            .unwrap()
            .map(|found| found["settle"].0.len())
    };
    assert_eq!(at(first), Some(0), "the untyped caller did not exist yet");
    assert_eq!(at(second), Some(1));
    assert_eq!(
        at(second + 1000),
        None,
        "a generation that is not retained is not read"
    );
}

/// `callers` untyped `book.settle()` call sites across distinct files, beside
/// the `Ledger.settle` they name. Every one lands in the ledger, none is an edge.
fn many_untyped_callers(callers: usize) -> Store {
    let names: Vec<String> = (0..callers)
        .map(|index| format!("many_{index:03}.py"))
        .collect();
    let bodies: Vec<String> = (0..callers)
        .map(|index| format!("def caller_{index}(book):\n    return book.settle()\n"))
        .collect();
    let mut files = vec![("ledger.py", LEDGER.to_string())];
    for (name, body) in names.iter().zip(bodies.into_iter()) {
        files.push((name.as_str(), body));
    }
    store_of(&files)
}

/// `sites_omitted` as the wire carries it: absent means none were trimmed.
fn sites_omitted(namesakes: &devmap_query::UnresolvedNamesakes) -> usize {
    serde_json::to_value(namesakes)
        .unwrap()
        .get("sites_omitted")
        .and_then(serde_json::Value::as_u64)
        .map_or(0, |omitted| usize::try_from(omitted).unwrap())
}

fn req_at(target: &str, token_budget: u32) -> Request<String> {
    Request {
        token_budget,
        ..req(target)
    }
}

/// The ledger's candidates are advisory data, and they were the one part of an
/// `impact` answer no budget touched: 400 sites could ride on a 1,500-token
/// call. They are charged to a share of the caller's budget now, and the sites
/// the share could not hold are counted, not dropped.
#[test]
fn candidates_beyond_the_budget_share_are_counted_not_listed() {
    let store = many_untyped_callers(40);
    let engine = StoreQueryEngine::new(&store);

    let full = engine.impact(req_at("Ledger.settle", 100_000)).unwrap();
    let full = full.unresolved_namesakes.expect("checked");
    assert_eq!(
        full.sites.len(),
        40,
        "the premise: all 40 are in the ledger"
    );
    assert_eq!(
        sites_omitted(&full),
        0,
        "a budget that holds them trims none"
    );

    let tight = engine.impact(req_at("Ledger.settle", 1_500)).unwrap();
    let note = tight.walk_incomplete.clone().unwrap_or_default();
    let tight = tight.unresolved_namesakes.expect("checked");
    assert!(
        !tight.sites.is_empty() && tight.sites.len() < 40,
        "a quarter of 1,500 tokens holds some of 40 sites, not all and not none: {}",
        tight.sites.len()
    );
    assert_eq!(
        tight.sites.len() + sites_omitted(&tight),
        full.sites.len(),
        "listed plus omitted must account for every site the ledger held"
    );
    assert_eq!(
        tight.sites[..],
        full.sites[..tight.sites.len()],
        "the listed sites are a prefix of the full read, in the same order"
    );
    assert!(!tight.truncated, "no per-name cap bit; only the budget did");
    assert!(
        note.contains("40 unresolved call site(s) name settle"),
        "walk_incomplete must name what the ledger held, not what fitted: {note:?}"
    );
}

/// The per-name cap and the budget share are two different signals and both
/// stay honest when both bite.
#[test]
fn a_capped_ledger_read_trimmed_by_budget_keeps_both_signals() {
    let store = many_untyped_callers(MAX_NAMESAKE_SITES_PER_NAME + 10);
    let engine = StoreQueryEngine::new(&store);

    let answer = engine.impact(req_at("Ledger.settle", 1_500)).unwrap();
    let note = answer.walk_incomplete.clone().unwrap_or_default();
    let namesakes = answer.unresolved_namesakes.expect("checked");

    assert!(namesakes.truncated, "the per-name cap bit");
    assert!(sites_omitted(&namesakes) > 0, "and so did the budget");
    assert_eq!(
        namesakes.sites.len() + sites_omitted(&namesakes),
        MAX_NAMESAKE_SITES_PER_NAME
    );
    assert!(
        note.contains(&format!("at least {MAX_NAMESAKE_SITES_PER_NAME}")),
        "{note:?}"
    );
}

/// A namesake-dominated answer is no longer several times its budget.
#[test]
fn a_namesake_dominated_answer_stays_near_its_budget() {
    let store = many_untyped_callers(40);
    let engine = StoreQueryEngine::new(&store);
    let budget = 600u32;

    let answer = engine.impact(req_at("Ledger.settle", budget)).unwrap();
    let bytes = serde_json::to_string(&answer).unwrap().len();

    let allowed = budget as usize * devmap_query::BYTES_PER_TOKEN as usize * 3 / 2;
    assert!(
        bytes <= allowed,
        "{bytes} bytes for a {budget}-token budget (allowed {allowed})"
    );
}

/// Sites that fit are not trimmed, and the wire form gains no key.
#[test]
fn candidates_that_fit_keep_their_wire_form() {
    let store = store_of(&[
        ("ledger.py", LEDGER.to_string()),
        ("untyped.py", UNTYPED.to_string()),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let wire =
        serde_json::to_value(engine.impact(req_at("Ledger.settle", 1_500)).unwrap()).unwrap();
    let namesakes = &wire["unresolved_namesakes"];
    assert_eq!(namesakes["sites"].as_array().map(Vec::len), Some(1));
    assert!(
        namesakes.get("sites_omitted").is_none(),
        "nothing was trimmed, so nothing is reported: {namesakes}"
    );
}

#[test]
fn cstyle_split_namesakes_keep_c_like_java_and_csharp_apart() {
    // Two classes in each group or an untyped receiver keep the call unbound in
    // the ledger so `unresolved_namesakes` must filter by `LangFamily::admits`.
    let c_lib = "int shared_op(int x) { return x; }\n";
    let cpp_caller = "void cpp_call(void *p) { ((struct Unknown *)p)->shared_op(1); }\n";
    let java_decl = "class JDecl { int shared_op(int x) { return x; } }\n";
    let java_caller = "class JSvc { void run(Object u) { u.shared_op(1); } }\n";
    let cs_decl = "class CDecl { int shared_op(int x) { return x; } }\n";
    let cs_caller = "class CSvc { void Run(dynamic u) { u.shared_op(1); } }\n";
    let store = store_of(&[
        ("c/lib.c", c_lib.to_string()),
        ("cpp/use.cpp", cpp_caller.to_string()),
        ("java/JDecl.java", java_decl.to_string()),
        ("java/JSvc.java", java_caller.to_string()),
        ("cs/CDecl.cs", cs_decl.to_string()),
        ("cs/CSvc.cs", cs_caller.to_string()),
    ]);
    let engine = StoreQueryEngine::new(&store);

    let c_impact = engine.impact(req("c/lib.c::shared_op")).unwrap();
    let c_namesakes = c_impact.unresolved_namesakes.expect("checked for C");
    let c_files: Vec<&str> = c_namesakes
        .sites
        .iter()
        .map(|s| s.source_file.as_str())
        .collect();
    assert_eq!(c_files, vec!["cpp/use.cpp"], "{c_namesakes:?}");
    assert_eq!(
        c_namesakes.other_language_sites, 2,
        "Java and C# sites must be excluded from C target: {c_namesakes:?}"
    );

    let java_impact = engine
        .impact(req("java/JDecl.java::JDecl.shared_op"))
        .unwrap();
    let java_namesakes = java_impact.unresolved_namesakes.expect("checked for Java");
    let java_files: Vec<&str> = java_namesakes
        .sites
        .iter()
        .map(|s| s.source_file.as_str())
        .collect();
    assert_eq!(java_files, vec!["java/JSvc.java"], "{java_namesakes:?}");
    assert_eq!(
        java_namesakes.other_language_sites, 2,
        "C++ and C# sites must be excluded from Java target: {java_namesakes:?}"
    );
}

#[test]
fn generic_family_namesake_is_counted_as_other_language_not_listed() {
    let mut target_ext = extract_file("misc/a.rs", "pub fn shared_generic() {}\n");
    target_ext.file_path = "misc/a.unknown_ext".to_string();
    target_ext.language = "unknown_a".to_string();
    for s in &mut target_ext.symbols {
        s.qualified_name = s.qualified_name.replace("misc/a.rs", "misc/a.unknown_ext");
    }

    let mut caller_ext = extract_file("misc/b.rs", "pub fn run() { shared_generic(); }\n");
    caller_ext.file_path = "misc/b.unknown_ext".to_string();
    caller_ext.language = "unknown_b".to_string();
    for s in &mut caller_ext.symbols {
        s.qualified_name = s.qualified_name.replace("misc/b.rs", "misc/b.unknown_ext");
    }
    for c in &mut caller_ext.calls {
        if let Some(ref mut caller) = c.caller_symbol {
            *caller = caller.replace("misc/b.rs", "misc/b.unknown_ext");
        }
    }

    let extractions = vec![target_ext, caller_ext];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();

    let answer = StoreQueryEngine::new(&store)
        .impact(req("misc/a.unknown_ext::shared_generic"))
        .unwrap();
    let namesakes = answer.unresolved_namesakes.expect("checked");
    assert!(
        namesakes.sites.is_empty(),
        "LangFamily::Generic must not admit another Generic file via unresolved_namesakes: {namesakes:?}"
    );
    assert_eq!(namesakes.other_language_sites, 1, "{namesakes:?}");
}

#[test]
fn ts_subpath_namespace_reexport_and_factory_chains_populate_impact_items() {
    let root_pkg =
        devmap_extract::workspaces::parse_package_json(r#"{"workspaces": ["packages/*"]}"#)
            .unwrap();
    let zod_pkg = devmap_extract::workspaces::parse_package_json(
        r#"{
            "name": "zod",
            "exports": {
                "./v4": {
                    "types": "./v4/index.d.ts",
                    "import": "./dist/v4/index.js"
                }
            }
        }"#,
    )
    .unwrap();
    let linked = devmap_extract::workspaces::link_workspaces(&[
        ("package.json".into(), root_pkg),
        ("packages/zod/package.json".into(), zod_pkg),
    ]);
    let manifests = devmap_extract::ProjectManifests {
        ts_workspaces: linked.packages,
        ..devmap_extract::ProjectManifests::default()
    };

    let files = [
        (
            "packages/zod/src/v4/classic/schemas.ts",
            "export class ZodString {\n\
               regex(re: RegExp): ZodString { return this; }\n\
             }\n\
             export class OtherMatcher {\n\
               regex(re: RegExp): OtherMatcher { return this; }\n\
             }\n\
             export function string(): ZodString { return new ZodString(); }\n\
             export function discriminatedUnion(key: string) { return key; }\n",
        ),
        (
            "packages/zod/src/v4/classic/index.ts",
            "export * from './schemas.js';\n",
        ),
        (
            "packages/zod/src/v4/index.ts",
            "export * as z from './classic/index.js';\n",
        ),
        (
            "packages/zod/src/v4/core/memoizer.ts",
            "export class Memoizer {\n\
               alloc(n: number): number { return n; }\n\
             }\n\
             export class OtherPool {\n\
               alloc(n: number): number { return n; }\n\
             }\n",
        ),
        (
            "packages/zod/src/v4/core/schemas.ts",
            "import { Memoizer } from './memoizer.js';\n\
             const memo = new Memoizer();\n\
             export function boundAlloc() { return memo.alloc(8); }\n",
        ),
        (
            "packages/bench/use.ts",
            "import { z } from 'zod/v4';\n\
             export function run() {\n\
               z.discriminatedUnion('kind');\n\
               z.string().regex(/^[a-z]+$/);\n\
             }\n",
        ),
        (
            "packages/bench/dynamic.ts",
            "export function dynamicCaller(untyped: any) {\n\
               untyped.regex(/x/);\n\
               untyped.alloc(4);\n\
             }\n",
        ),
    ];

    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(&manifests);
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // 1. Workspace subpath + namespace re-export factory call: bound in items, zero unresolved namesakes.
    let du_impact = engine
        .impact(req(
            "packages/zod/src/v4/classic/schemas.ts::discriminatedUnion",
        ))
        .unwrap();
    assert!(
        du_impact
            .items
            .iter()
            .any(|edge| edge.source_symbol == "packages/bench/use.ts::run"),
        "discriminatedUnion caller must appear in items: {:?}",
        du_impact.items
    );
    let du_namesakes = du_impact.unresolved_namesakes.expect("checked");
    assert!(
        du_namesakes.sites.is_empty(),
        "bound discriminatedUnion call must not remain in unresolved_namesakes: {du_namesakes:?}"
    );
    assert!(
        du_impact.walk_incomplete.is_none(),
        "walk should be complete when all callers are bound: {:?}",
        du_impact.walk_incomplete
    );

    // 2. Fluent chain on namespace-rooted factory: bound caller in items, genuinely untyped caller in unresolved_namesakes.
    let regex_impact = engine
        .impact(req(
            "packages/zod/src/v4/classic/schemas.ts::ZodString.regex",
        ))
        .unwrap();
    assert!(
        regex_impact
            .items
            .iter()
            .any(|edge| edge.source_symbol == "packages/bench/use.ts::run"),
        "z.string().regex(...) caller must appear in items: {:?}",
        regex_impact.items
    );
    let regex_namesakes = regex_impact.unresolved_namesakes.expect("checked");
    let regex_unresolved_sources: Vec<&str> = regex_namesakes
        .sites
        .iter()
        .map(|s| s.source_symbol.as_str())
        .collect();
    assert_eq!(
        regex_unresolved_sources,
        vec!["packages/bench/dynamic.ts::dynamicCaller"],
        "only the genuinely untyped receiver should stay in unresolved_namesakes: {regex_namesakes:?}"
    );

    // 3. Typed receiver method call: bound caller in items, genuinely untyped caller in unresolved_namesakes.
    let alloc_impact = engine
        .impact(req("packages/zod/src/v4/core/memoizer.ts::Memoizer.alloc"))
        .unwrap();
    assert!(
        alloc_impact
            .items
            .iter()
            .any(|edge| edge.source_symbol == "packages/zod/src/v4/core/schemas.ts::boundAlloc"),
        "memo.alloc(...) caller must appear in items: {:?}",
        alloc_impact.items
    );
    let alloc_namesakes = alloc_impact.unresolved_namesakes.expect("checked");
    let alloc_unresolved_sources: Vec<&str> = alloc_namesakes
        .sites
        .iter()
        .map(|s| s.source_symbol.as_str())
        .collect();
    assert_eq!(
        alloc_unresolved_sources,
        vec!["packages/bench/dynamic.ts::dynamicCaller"],
        "only the genuinely untyped receiver should stay in unresolved_namesakes: {alloc_namesakes:?}"
    );
}

#[test]
fn explained_unresolved_sites_are_excluded_from_unresolved_namesakes() {
    let store = store_of(&[
        (
            "src/util.py",
            "def len(items):\n    return 0\n\ndef join(parts):\n    return ''\n".to_string(),
        ),
        (
            "src/use_explained.py",
            "import external_pkg\n\ndef f(xs):\n    a = len(xs)\n    b = external_pkg.join(xs)\n    return a, b\n"
                .to_string(),
        ),
    ]);
    let engine = StoreQueryEngine::new(&store);
    let answer = engine.impact(req("src/util.py::len")).unwrap();
    let namesakes = answer.unresolved_namesakes.expect("checked");
    assert!(
        namesakes.sites.is_empty(),
        "builtin `len` call must not leak into unresolved_namesakes: {:?}",
        namesakes.sites
    );
    assert!(
        !answer
            .walk_incomplete
            .as_deref()
            .unwrap_or_default()
            .contains("unresolved_namesakes"),
        "explained sites must not mark walk_incomplete: {:?}",
        answer.walk_incomplete
    );

    let ext_answer = engine.impact(req("src/util.py::join")).unwrap();
    let ext_namesakes = ext_answer.unresolved_namesakes.expect("checked");
    assert!(
        ext_namesakes.sites.is_empty(),
        "external `external_pkg.join` call must not leak into unresolved_namesakes: {:?}",
        ext_namesakes.sites
    );
}

#[test]
fn impact_layered_many_with_40_seeds_checks_all_without_names_not_checked() {
    let mut lib = String::new();
    let mut callers = String::new();
    let mut targets = Vec::with_capacity(40);
    for i in 0..40 {
        lib.push_str(&format!("pub fn seed_{i}() -> i32 {{ {i} }}\n"));
        callers.push_str(&format!(
            "pub fn caller_{i}() -> i32 {{ crate::seed_{i}() }}\n"
        ));
        targets.push(format!("src/lib.rs::seed_{i}"));
    }
    let store = store_of(&[("src/lib.rs", lib), ("src/callers.rs", callers)]);
    let engine = StoreQueryEngine::new(&store);
    let layered = engine
        .impact_layered_many(&targets, 32_000, 0.0, 3)
        .unwrap();
    let namesakes = layered
        .edges
        .unresolved_namesakes
        .as_ref()
        .expect("40 seeds should be checked");
    assert_eq!(namesakes.names.len(), 40);
    assert_eq!(namesakes.names_not_checked, 0);
    assert!(
        layered.edges.walk_incomplete.is_none(),
        "expected complete walk for 40 clean seeds, got {:?}",
        layered.edges.walk_incomplete
    );
}

#[test]
fn impact_scopes_reached_unresolved_by_package_visibility_and_dependencies() {
    use devmap_extract::{PackageBoundary, PackageDependency, PackageManifestSet};

    let packages = PackageManifestSet::from_packages(vec![
        PackageBoundary {
            package_id: "rust:crates/alpha".into(),
            name: "alpha_crate".into(),
            ecosystem: "rust".into(),
            root_dir: "crates/alpha".into(),
            manifest_path: "crates/alpha/Cargo.toml".into(),
            is_root: false,
            member_prefixes: vec!["crates/alpha".into()],
            dependencies: vec![],
        },
        PackageBoundary {
            package_id: "rust:crates/beta".into(),
            name: "beta_crate".into(),
            ecosystem: "rust".into(),
            root_dir: "crates/beta".into(),
            manifest_path: "crates/beta/Cargo.toml".into(),
            is_root: false,
            member_prefixes: vec!["crates/beta".into()],
            dependencies: vec![PackageDependency {
                target_name: "alpha_crate".into(),
                target_package_id: Some("rust:crates/alpha".into()),
                kind: "cargo".into(),
            }],
        },
        PackageBoundary {
            package_id: "rust:crates/unrelated".into(),
            name: "unrelated_crate".into(),
            ecosystem: "rust".into(),
            root_dir: "crates/unrelated".into(),
            manifest_path: "crates/unrelated/Cargo.toml".into(),
            is_root: false,
            member_prefixes: vec!["crates/unrelated".into()],
            dependencies: vec![],
        },
    ]);

    let files = [
        (
            "crates/alpha/src/lib.rs",
            "pub fn entry() { terminate(); }\npub fn terminate() {}\nfn internal_step() {}\npub fn call_internal() { internal_step(); }\n",
        ),
        (
            "crates/beta/src/consumer.rs",
            "pub fn use_alpha(x: Unknown) { x.internal_step(); }\n",
        ),
        (
            "crates/unrelated/src/worker.rs",
            "pub fn other(w: Unknown) { w.terminate(); }\n",
        ),
    ];
    let extractions: Vec<_> = files
        .iter()
        .map(|(path, body)| extract_file(path, body))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                package_manifests: Some(packages),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // `entry` calls `terminate`, so `terminate` is reached, and `crates/unrelated`
    // has an unattributed `w.terminate()` call. Because `crates/unrelated` does not
    // depend on or import `crates/alpha`, `reached_unresolved` must not fire.
    let unrelated_answer = engine
        .impact(req("crates/alpha/src/lib.rs::terminate"))
        .unwrap();
    assert!(
        !unrelated_answer
            .walk_incomplete
            .as_deref()
            .unwrap_or_default()
            .contains("name a symbol this answer reached"),
        "unrelated package bare-name collision must not trigger reached_unresolved: {:?}",
        unrelated_answer.walk_incomplete
    );

    // `internal_step` is non-exported (`fn`, not `pub fn`). Even though `crates/beta`
    // depends on `crates/alpha` and has an unattributed `x.internal_step()`, it must
    // not trigger `reached_unresolved`.
    let private_answer = engine
        .impact(req("crates/alpha/src/lib.rs::internal_step"))
        .unwrap();
    assert!(
        !private_answer
            .walk_incomplete
            .as_deref()
            .unwrap_or_default()
            .contains("name a symbol this answer reached"),
        "non-exported symbol must ignore unattributed sites in dependent packages: {:?}",
        private_answer.walk_incomplete
    );
}
