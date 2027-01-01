//! Parity and cold-path regression tests for indexed `edge_facts` reads.
//!
//! Verifies that cold uncached `explore`, `impact_layered_with_cursor`, and
//! `ask`:
//!   1. Answer without calling `latest_edge_snapshot_in_tx`
//!      (`store.edge_snapshot_decode_calls() == 0`).
//!   2. Produce byte-identical JSON output compared to a warm `GenerationEdges`
//!      snapshot traversal across confidence floors, blast-radius cursors,
//!      unresolved namesakes, leaf symbols, and fallback paths (missing symbol
//!      indexes or live edge anomaly).

use devmap_analyze::analyze;
use devmap_extract::{extract_file, Extraction};
use devmap_query::engine::StoreQueryEngine;
use devmap_query::model::{BlastBandCursor, Request};
use devmap_query::SymbolScope;
use devmap_resolve::Resolver;
use devmap_store::Store;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn build_corpus() -> Vec<Extraction> {
    vec![
        extract_file(
            "src/core.py",
            "def leaf_helper(x):\n    \"\"\"Compute leaf helper value.\"\"\"\n    return x + 1\n\n\
             def shared_kernel(x):\n    \"\"\"Core kernel pipeline.\"\"\"\n    return leaf_helper(x) * 2\n",
        ),
        extract_file(
            "src/service.py",
            "from src.core import shared_kernel\n\n\
             def handle_request(req):\n    \"\"\"Handle incoming service request.\"\"\"\n    return shared_kernel(req)\n\n\
             def dynamic_dispatch(obj, val):\n    # Unresolved namesake call to shared_kernel\n    return obj.shared_kernel(val)\n",
        ),
        extract_file(
            "src/api.py",
            "from src.service import handle_request\n\n\
             def api_entry(payload):\n    \"\"\"API entrypoint calling service handler.\"\"\"\n    return handle_request(payload)\n",
        ),
        extract_file(
            "src/alt.py",
            "from src.core import shared_kernel\n\n\
             def alt_caller(n):\n    return shared_kernel(n)\n",
        ),
    ]
}

fn build_two_gen_store(label: &str) -> (PathBuf, PathBuf, u32) {
    let dir = std::env::temp_dir().join(format!(
        "devmap-cold-edge-parity-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    let save = |exts: &[Extraction]| {
        let mut resolver = Resolver::new();
        resolver.index_extractions(exts);
        let resolution = resolver.resolve_all(exts).unwrap();
        let analysis = analyze(exts, &resolution);
        store.save_generation(exts, &resolution, &analysis).unwrap()
    };
    let g1 = save(&build_corpus());
    let g2 = save(&build_corpus());
    assert!(g2 > g1);
    drop(store);
    (dir, db_path, g2)
}

#[test]
fn cold_explore_impact_and_ask_skip_snapshot_decode_and_match_warm_json() {
    let (dir, db_path, generation) = build_two_gen_store("parity");

    // --- 1. explore across confidence floors & cursors ---
    for min_confidence in [0.0f32, 0.5, 1.0] {
        for query in [
            "shared_kernel",
            "src/core.py::leaf_helper",
            "handle_request",
        ] {
            let cold_store = one_question_store(&db_path);
            let cold_engine = StoreQueryEngine::new(&cold_store);
            let cold_report = cold_engine
                .explore(query, 5, 4_000, min_confidence, 3)
                .unwrap();
            assert_eq!(
                cold_store.edge_snapshot_decode_calls(),
                0,
                "cold explore({query}, {min_confidence}) must not decode generation_edge_snapshots"
            );

            let warm_store = Store::open_read_only(&db_path).unwrap();
            let _ = warm_store.generation_edges().unwrap().unwrap();
            assert_eq!(warm_store.edge_snapshot_decode_calls(), 1);
            let warm_engine = StoreQueryEngine::new(&warm_store);
            let warm_report = warm_engine
                .explore(query, 5, 4_000, min_confidence, 3)
                .unwrap();

            assert_eq!(
                serde_json::to_string(&cold_report).unwrap(),
                serde_json::to_string(&warm_report).unwrap(),
                "explore JSON parity mismatch for query={query} min_confidence={min_confidence}"
            );
        }
    }

    // --- 2. impact_layered_with_cursor across confidence floors, unresolved namesakes, and cursors ---
    for min_confidence in [0.0f32, 0.5, 1.0] {
        for target in [
            "src/core.py::shared_kernel",
            "src/core.py::leaf_helper",
            "shared_kernel",
            "src/service.py::handle_request",
        ] {
            let cold_store = one_question_store(&db_path);
            let cold_engine = StoreQueryEngine::new(&cold_store);
            let req = Request {
                query: target.to_string(),
                token_budget: 4_000,
                min_confidence,
                max_depth: 3,
            };
            let cold_impact = cold_engine
                .impact_layered_with_cursor(req.clone(), None)
                .unwrap();
            assert_eq!(
                cold_store.edge_snapshot_decode_calls(),
                0,
                "cold impact({target}, {min_confidence}) must not decode generation_edge_snapshots"
            );

            let warm_store = Store::open_read_only(&db_path).unwrap();
            let _ = warm_store.generation_edges().unwrap().unwrap();
            let warm_engine = StoreQueryEngine::new(&warm_store);
            let warm_impact = warm_engine.impact_layered_with_cursor(req, None).unwrap();

            assert_eq!(
                serde_json::to_string(&cold_impact).unwrap(),
                serde_json::to_string(&warm_impact).unwrap(),
                "impact JSON parity mismatch for target={target} min_confidence={min_confidence}"
            );

            // Plain `impact` (non-layered) must also skip snapshot decode and match warm JSON.
            let cold_plain_store = one_question_store(&db_path);
            let cold_plain = StoreQueryEngine::new(&cold_plain_store)
                .impact(Request {
                    query: target.to_string(),
                    token_budget: 4_000,
                    min_confidence,
                    max_depth: 3,
                })
                .unwrap();
            assert_eq!(
                cold_plain_store.edge_snapshot_decode_calls(),
                0,
                "cold plain impact({target}, {min_confidence}) should not decode generation_edge_snapshots"
            );
            let warm_plain_store = Store::open_read_only(&db_path).unwrap();
            let _ = warm_plain_store.generation_edges().unwrap().unwrap();
            let warm_plain = StoreQueryEngine::new(&warm_plain_store)
                .impact(Request {
                    query: target.to_string(),
                    token_budget: 4_000,
                    min_confidence,
                    max_depth: 3,
                })
                .unwrap();
            assert_eq!(
                serde_json::to_string(&cold_plain).unwrap(),
                serde_json::to_string(&warm_plain).unwrap(),
                "plain impact JSON parity mismatch for target={target} min_confidence={min_confidence}"
            );
        }
    }

    // Cursor pagination parity (page_limit = 1 forces a second page cursor).
    {
        let cursor = BlastBandCursor {
            generation_id: Some(generation),
            depth: 1,
            after_symbol: None,
            page_limit: Some(1),
        };
        let req = Request {
            query: "src/core.py::shared_kernel".to_string(),
            token_budget: 4_000,
            min_confidence: 0.0,
            max_depth: 3,
        };
        let cold_store = one_question_store(&db_path);
        let cold_page = StoreQueryEngine::new(&cold_store)
            .impact_layered_with_cursor(req.clone(), Some(&cursor))
            .unwrap();
        assert_eq!(cold_store.edge_snapshot_decode_calls(), 0);

        let warm_store = Store::open_read_only(&db_path).unwrap();
        let _ = warm_store.generation_edges().unwrap().unwrap();
        let warm_page = StoreQueryEngine::new(&warm_store)
            .impact_layered_with_cursor(req, Some(&cursor))
            .unwrap();
        assert_eq!(
            serde_json::to_string(&cold_page).unwrap(),
            serde_json::to_string(&warm_page).unwrap(),
            "cursor-paginated impact JSON parity mismatch"
        );
    }

    // --- 3. ask across confidence floors ---
    for min_confidence in [0.0f32, 0.5, 1.0] {
        let cold_store = one_question_store(&db_path);
        let cold_ask = StoreQueryEngine::new(&cold_store)
            .ask(
                "core kernel pipeline service request",
                4_000,
                min_confidence,
            )
            .unwrap();
        assert_eq!(
            cold_store.edge_snapshot_decode_calls(),
            0,
            "cold ask(min_confidence={min_confidence}) must not decode generation_edge_snapshots"
        );

        let warm_store = Store::open_read_only(&db_path).unwrap();
        let _ = warm_store.generation_edges().unwrap().unwrap();
        let warm_ask = StoreQueryEngine::new(&warm_store)
            .ask(
                "core kernel pipeline service request",
                4_000,
                min_confidence,
            )
            .unwrap();

        assert_eq!(
            serde_json::to_string(&cold_ask).unwrap(),
            serde_json::to_string(&warm_ask).unwrap(),
            "ask JSON parity mismatch for min_confidence={min_confidence}"
        );
    }

    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn cold_queries_fall_back_cleanly_when_symbol_indexes_are_absent() {
    let (dir, db_path, _) = build_two_gen_store("fallback");

    // Capture indexed baseline JSON before dropping the optional indexes.
    let baseline_store = one_question_store(&db_path);
    let baseline_impact = StoreQueryEngine::new(&baseline_store)
        .impact_layered_with_cursor(
            Request {
                query: "src/core.py::shared_kernel".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            },
            None,
        )
        .unwrap();
    assert_eq!(baseline_store.edge_snapshot_decode_calls(), 0);
    drop(baseline_store);

    // Drop one additive symbol index to simulate a pre-existing schema 48 store.
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute_batch(&format!(
        "DROP INDEX {};",
        devmap_store::EDGE_FACTS_SOURCE_SYMBOL_INDEX
    ))
    .unwrap();
    drop(raw);

    let fallback_store = one_question_store(&db_path);
    let fallback_impact = StoreQueryEngine::new(&fallback_store)
        .impact_layered_with_cursor(
            Request {
                query: "src/core.py::shared_kernel".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            },
            None,
        )
        .unwrap();
    assert_eq!(
        fallback_store.edge_snapshot_decode_calls(),
        1,
        "missing symbol index must fall back to generation_edge_snapshots"
    );
    assert_eq!(
        serde_json::to_string(&baseline_impact).unwrap(),
        serde_json::to_string(&fallback_impact).unwrap(),
    );
    drop(fallback_store);
    std::fs::remove_dir_all(dir).unwrap();
}

fn build_store(label: &str, generations: &[Vec<Extraction>]) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "devmap-cold-edge-parity-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).unwrap();
    for exts in generations {
        let mut resolver = Resolver::new();
        resolver.index_extractions(exts);
        let resolution = resolver.resolve_all(exts).unwrap();
        let analysis = analyze(exts, &resolution);
        store.save_generation(exts, &resolution, &analysis).unwrap();
    }
    (dir, db_path)
}

/// Several languages, with what the four Python files above do not have: a
/// component whose name a function shares, a component nothing calls by name,
/// packages and their files, containers and members, one name in two files, and
/// calls repeated between the same two symbols.
fn mixed_corpus() -> Vec<Extraction> {
    [
        (
            "web/Card.svelte",
            "<script lang=\"ts\">\n  import Badge from './Badge.svelte';\n  import { format } from './format';\n  \
             export let label: string;\n  function render() { return format(label); }\n</script>\n<Badge />{render()}\n",
        ),
        (
            "web/Badge.svelte",
            "<script lang=\"ts\">\n  import { format } from './format';\n  const text = format('x');\n</script>\n<b>{text}</b>\n",
        ),
        (
            "web/format.ts",
            "export function format(value: string): string { return pad(value) + pad(value); }\n\
             function pad(value: string): string { return ' ' + value; }\n\
             export function Badge(): string { return format('badge'); }\n\
             export class Formatter {\n  run(v: string) { return this.step(format(v)); }\n  step(v: string) { return pad(v); }\n}\n",
        ),
        (
            "web/index.ts",
            "import { format, Formatter } from './format';\nexport { format } from './format';\n\
             export function boot() { const f = new Formatter(); return f.run(format('a')); }\n",
        ),
        (
            "svc/store/store.go",
            "package store\n\ntype Store struct{}\n\nfunc New() *Store { return &Store{} }\n\n\
             func (s *Store) Load(id string) string { return s.read(id) }\n\nfunc (s *Store) read(id string) string { return id }\n",
        ),
        (
            "svc/main.go",
            "package main\n\nimport \"example.com/svc/store\"\n\nfunc main() {\n\ts := store.New()\n\t_ = s.Load(\"a\")\n\thelper()\n}\n\nfunc helper() {}\n",
        ),
        (
            "core/src/lib.rs",
            "pub mod parse;\nuse crate::parse::Parser;\n\npub trait Run { fn run(&self) -> u32; }\n\n\
             impl Run for Parser { fn run(&self) -> u32 { helper(self.width()) } }\n\npub fn helper(n: u32) -> u32 { n + 1 }\n",
        ),
        (
            "core/src/parse.rs",
            "pub struct Parser { width: u32 }\n\nimpl Parser {\n    pub fn new(width: u32) -> Self { Self { width } }\n    \
             pub fn width(&self) -> u32 { crate::helper(self.width) }\n}\n",
        ),
        (
            "jobs/run.py",
            "from jobs.base import Base\n\nclass Job(Base):\n    def run(self):\n        return self.helper() + helper()\n\n\
             def helper():\n    return 1\n\ndef unused():\n    return helper()\n",
        ),
        (
            "jobs/base.py",
            "class Base:\n    def helper(self):\n        return 0\n\n    def run(self):\n        raise NotImplementedError\n",
        ),
        // What follows is refused with close matches from other files: a leaf
        // whose file did not parse whole, jobs read by pattern, and a file
        // node that nothing leads to.
        (
            "names/broken.py",
            "def load_item(x):\n    return x\n\ndef cut(:\n    return (\n",
        ),
        (
            "names/fine.py",
            "def load_items(x):\n    return x\n\ndef load_all(x):\n    return load_items(x)\n",
        ),
        (
            ".github/workflows/ci.yml",
            "on: push\njobs:\n  build-one:\n    runs-on: ubuntu-latest\n    steps:\n      - run: make one\n  \
             build-all:\n    needs: build-one\n    runs-on: ubuntu-latest\n    steps:\n      - run: make all\n",
        ),
        ("Makefile", "all: one\n\ttrue\n\none:\n\ttrue\n"),
        (
            "names/makefile.py",
            "class Makefile2:\n    pass\n\ndef makefile_x():\n    return Makefile2()\n",
        ),
    ]
    .into_iter()
    .map(|(path, source)| extract_file(path, source))
    .collect()
}

/// An answer, or the refusal in its place: a refusal has to be the same too.
fn shown<T: serde::Serialize>(answer: anyhow::Result<T>) -> String {
    match answer {
        Ok(answer) => serde_json::to_string(&answer).unwrap(),
        Err(error) => format!("refused: {error:#}"),
    }
}

/// Where two answers part, with a little of each: a whole one is kilobytes.
fn first_difference(by_index: &str, decoded: &str) -> String {
    let (left, right) = (by_index.as_bytes(), decoded.as_bytes());
    let at = left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let around = |text: &[u8]| {
        let window = &text[at.saturating_sub(200).min(text.len())..(at + 200).min(text.len())];
        String::from_utf8_lossy(window).into_owned()
    };
    format!(
        "\n  by index …{}\n  decoded  …{}",
        around(left),
        around(right)
    )
}

/// A handle opened for one question, as the `explore`, `impact` and `ask`
/// commands open theirs.
fn one_question_store(db_path: &Path) -> Store {
    let store = Store::open_read_only(db_path).unwrap();
    store.read_edges_by_index();
    store
}

fn warm_store(db_path: &Path) -> Store {
    let store = Store::open_read_only(db_path).unwrap();
    store.generation_edges().unwrap().unwrap();
    store
}

/// Every query `ask`s one graph question on a handle of its own that reads by
/// index and on one that holds the decoded edges, and returns how many of the
/// first kind never decoded them.
fn compare_every_way(db_path: &Path, targets: &BTreeSet<String>) -> usize {
    let warm = warm_store(db_path);
    let warm_engine = StoreQueryEngine::new(&warm);
    let mut by_index = 0;
    let mut mismatches = Vec::new();
    for target in targets {
        for min_confidence in [0.0f32, 0.6, 1.0] {
            let request = Request {
                query: target.clone(),
                token_budget: 6_000,
                min_confidence,
                max_depth: 3,
            };
            let mut check = |what: &str, ask: &dyn Fn(&StoreQueryEngine) -> String| {
                let cold = one_question_store(db_path);
                let cold_answer = ask(&StoreQueryEngine::new(&cold));
                let warm_answer = ask(&warm_engine);
                by_index += usize::from(cold.edge_snapshot_decode_calls() == 0);
                if cold_answer != warm_answer {
                    mismatches.push(format!(
                        "{what} {target:?} at {min_confidence}: {}",
                        first_difference(&cold_answer, &warm_answer)
                    ));
                }
            };
            check("impact", &|engine| shown(engine.impact(request.clone())));
            check("impact --layers", &|engine| {
                shown(engine.impact_layered_with_cursor(request.clone(), None))
            });
            check("explore", &|engine| {
                shown(engine.explore(target, 5, 6_000, min_confidence, 3))
            });
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} answers differ; the first few:\n{}",
        mismatches.len(),
        mismatches[..mismatches.len().min(12)].join("\n")
    );
    by_index
}

/// Every symbol and file the graph names, each symbol's bare and dotted name,
/// each component's name, and module and package spellings.
#[test]
fn a_mixed_language_graph_answers_the_same_by_index_and_decoded() {
    let mut edited = mixed_corpus();
    let (dir, db_path) = {
        let first = mixed_corpus();
        edited[2] = extract_file(
            "web/format.ts",
            "export function format(value: string): string { return pad(value); }\n\
             function pad(value: string): string { return ' ' + value; }\n\
             export function Badge(): string { return format('badge'); }\n\
             export class Formatter {\n  run(v: string) { return this.step(format(v)); }\n  step(v: string) { return pad(v); }\n}\n",
        );
        build_store("mixed", &[first, edited])
    };

    let mut targets: BTreeSet<String> = [
        "Card",
        "badge",
        "web",
        "store",
        "svc/store",
        "core",
        "jobs",
        "jobs.run",
        "parse",
        "crate::parse",
        "store::New",
        "Formatter::run",
        "nothing_here",
        "Makefile",
        "web/none.ts",
        "",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let mut kinds = BTreeSet::new();
    let warm = warm_store(&db_path);
    for edge in warm.latest_edges(0.0).unwrap() {
        kinds.insert(edge.edge_kind);
        for (symbol, path) in [
            (edge.source_symbol, edge.source_file),
            (edge.target_symbol, edge.target_file),
        ] {
            if let Some((_, name)) = symbol.split_once("::") {
                targets.insert(name.to_string());
                targets.insert(name.rsplit(['.', ':']).next().unwrap().to_string());
            }
            if let Some(stem) = Path::new(&path).file_stem() {
                targets.insert(stem.to_string_lossy().into_owned());
            }
            targets.insert(symbol);
            targets.insert(path);
        }
    }
    for kind in ["Calls", "Contains", "Imports", "MemberOf", "Extends"] {
        assert!(kinds.contains(kind), "no {kind} edge in {kinds:?}");
    }
    let by_index = compare_every_way(&db_path, &targets);
    assert!(
        by_index > targets.len(),
        "only {by_index} answers were read by index; {} targets",
        targets.len()
    );
    drop(warm); // Windows does not remove an open file.
    std::fs::remove_dir_all(dir).unwrap();
}

/// `ask` in a scope, and over more neighbours than it keeps: which ones it keeps
/// depends on the order the edges are read in.
#[test]
fn ask_answers_the_same_by_index_and_decoded_in_a_scope_and_at_the_node_cap() {
    let callers = |file: usize| {
        let mut source = String::from("from big.hub import central_hub\n\n");
        for n in 0..1_300 {
            // Names whose order is not the order they were written in.
            let name = (n * 7_919) % 100_003;
            source.push_str(&format!(
                "def caller_{name:06}_{file}():\n    return central_hub()\n\n"
            ));
        }
        extract_file(&format!("big/callers_{file}.py"), &source)
    };
    let mut corpus = mixed_corpus();
    corpus.push(extract_file(
        "big/hub.py",
        "def central_hub():\n    \"\"\"Central hub dispatch.\"\"\"\n    return inner_hub()\n\ndef inner_hub():\n    return 1\n",
    ));
    // The files arrive in two generations, so row order is not path order.
    corpus.extend([3, 2].map(callers));
    let first = corpus.clone();
    corpus.extend([1, 0].map(callers));
    let (dir, db_path) = build_store("ask-cap", &[first, corpus]);

    let warm = warm_store(&db_path);
    let scope = |paths: &[&str]| {
        let paths: Vec<String> = paths.iter().map(|path| path.to_string()).collect();
        SymbolScope::new(&paths, &[]).unwrap()
    };
    for (question, paths) in [
        ("central hub dispatch", &[][..]),
        (
            "central hub dispatch",
            &["big/callers_1.py", "big/hub.py"][..],
        ),
        ("format badge render", &["web"][..]),
        ("format badge render", &[][..]),
        ("helper run job", &["jobs", "core"][..]),
    ] {
        for min_confidence in [0.0f32, 0.6, 1.0] {
            let scope = scope(paths);
            let cold = one_question_store(&db_path);
            let by_index = shown(StoreQueryEngine::new(&cold).ask_scoped(
                question,
                8_000,
                min_confidence,
                scope.as_ref(),
            ));
            assert_eq!(cold.edge_snapshot_decode_calls(), 0, "{question} {paths:?}");
            let decoded = shown(StoreQueryEngine::new(&warm).ask_scoped(
                question,
                8_000,
                min_confidence,
                scope.as_ref(),
            ));
            assert_eq!(
                by_index, decoded,
                "{question} in {paths:?} at {min_confidence}"
            );
        }
    }

    // Past the walk's own node cap both read the decoded edges.
    let hub = BTreeSet::from([
        "big/hub.py::central_hub".to_string(),
        "inner_hub".to_string(),
    ]);
    compare_every_way(&db_path, &hub);
    drop(warm); // Windows does not remove an open file.
    std::fs::remove_dir_all(dir).unwrap();
}

/// A row that cannot be read is a refusal. Taken for "no edges on that side", it
/// sent the query to decode the whole snapshot and answer as if nothing was wrong.
#[test]
fn an_unreadable_edge_row_is_reported_and_not_worked_around() {
    let (dir, db_path) = build_store("unreadable", &[build_corpus()]);
    let (leaf, unsure) = ("src/api.py::api_entry", "src/alt.py::alt_caller");
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    // Nothing leads to either of them, not even the file that holds it.
    raw.execute(
        "DELETE FROM edge_facts
          WHERE target_id IN (SELECT id FROM symbol_texts WHERE text IN (?1, ?2))",
        [leaf, unsure],
    )
    .unwrap();
    let changed = raw
        .execute(
            "UPDATE edge_facts
                SET edge_kind = CAST(edge_kind AS BLOB),
                    confidence = CASE source_id WHEN unsure.id THEN 0.9 ELSE confidence END,
                    resolution = CASE source_id WHEN unsure.id THEN 'UniqueGlobal' ELSE resolution END
               FROM (SELECT id FROM symbol_texts WHERE text = ?2) AS unsure
              WHERE source_id IN (SELECT id FROM symbol_texts WHERE text IN (?1, ?2))",
            [leaf, unsure],
        )
        .unwrap();
    assert!(changed >= 2, "{changed}");
    drop(raw);

    let refused = |what: &str, ask: &dyn Fn(&StoreQueryEngine) -> anyhow::Result<()>| {
        let store = one_question_store(&db_path);
        let answer = ask(&StoreQueryEngine::new(&store));
        assert!(
            answer.is_err() && store.edge_snapshot_decode_calls() == 0,
            "{what}: {:?} after {} decodes",
            answer.map_err(|error| error.to_string()),
            store.edge_snapshot_decode_calls()
        );
    };
    // Impact finds nothing that leads here, so it looks at what this calls.
    refused("impact", &|engine| {
        engine
            .impact(Request {
                query: leaf.to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            })
            .map(drop)
    });
    // Nothing on either side at this floor, so explore looks below it.
    refused("explore", &|engine| {
        engine.explore(unsure, 5, 4_000, 1.0, 3).map(drop)
    });
    std::fs::remove_dir_all(dir).unwrap();
}

/// An edge whose file or symbol has lost its name is a refusal. Left out, it
/// made the list of callers shorter in an answer that looked whole.
#[test]
fn an_edge_with_a_lost_name_is_refused_by_index() {
    for (table, column, lost) in [
        ("paths", "path", "src/service.py"),
        ("symbol_texts", "text", "src/service.py::handle_request"),
    ] {
        let (dir, db_path) = build_store(&format!("lost-{table}"), &[build_corpus()]);
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        raw.pragma_update(None, "foreign_keys", false).unwrap();
        let sql = format!("DELETE FROM {table} WHERE {column} = ?1");
        assert_eq!(raw.execute(&sql, [lost]).unwrap(), 1);
        drop(raw);

        let refused = |what: &str, ask: &dyn Fn(&StoreQueryEngine) -> String| {
            let store = one_question_store(&db_path);
            let answer = ask(&StoreQueryEngine::new(&store));
            assert!(
                answer.starts_with("refused: ")
                    && answer.contains(&format!("which is not in `{table}`"))
                    && store.edge_snapshot_decode_calls() == 0,
                "{what} without the {table} row: {answer}"
            );
        };
        let kernel = "src/core.py::shared_kernel";
        refused("impact", &|engine| {
            shown(engine.impact(Request {
                query: kernel.to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            }))
        });
        refused("explore", &|engine| {
            shown(engine.explore(kernel, 5, 4_000, 0.0, 3))
        });
        refused("ask about what it calls", &|engine| {
            shown(engine.ask("core kernel pipeline", 4_000, 0.0))
        });
        refused("ask about itself", &|engine| {
            shown(engine.ask("incoming service request", 4_000, 0.0))
        });
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// A test is not listed as a neighbour, also when its file's path contains `::`.
#[test]
fn ask_knows_a_test_in_a_file_whose_path_holds_the_separator() {
    let caller = "pub fn wrap() -> u32 {\n    crate::core::kernel()\n}\n\n\
                  #[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_it() {\n        crate::core::kernel();\n    }\n}\n";
    let corpus = [
        (
            "src/core.rs",
            "pub fn kernel() -> u32 {\n    let frobnicate = 1;\n    frobnicate\n}\n",
        ),
        ("src/Plain.rs", caller),
        ("src/Foo::Bar.rs", caller),
    ]
    .map(|(path, source)| extract_file(path, source));
    let (dir, db_path) = build_store("separator", &[corpus.to_vec()]);
    for store in [one_question_store(&db_path), warm_store(&db_path)] {
        let answer = shown(StoreQueryEngine::new(&store).ask("frobnicate", 4_000, 0.0));
        for file in ["src/Plain.rs", "src/Foo::Bar.rs"] {
            assert!(answer.contains(&format!("{file}::wrap")), "{answer}");
        }
        assert!(!answer.contains("checks_it"), "{answer}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// Reading by index is for a handle that answers one question. A server's handle
/// decodes the edges for its first question and answers the rest from memory;
/// reading by index, it would go through every symbol name in the store and run
/// a query per hop for every one of them.
#[test]
fn a_handle_that_answers_many_questions_decodes_the_edges_once() {
    let (dir, db_path) = build_store("many-questions", &[mixed_corpus()]);
    let store = Store::open_read_only(&db_path).unwrap();
    let engine = StoreQueryEngine::new(&store);
    let mut decodes = Vec::new();
    for _ in 0..2 {
        engine.explore("format", 5, 4_000, 0.0, 3).unwrap();
        decodes.push(store.edge_snapshot_decode_calls());
        engine
            .impact(Request {
                query: "web/format.ts::pad".to_string(),
                token_budget: 4_000,
                min_confidence: 0.0,
                max_depth: 3,
            })
            .unwrap();
        decodes.push(store.edge_snapshot_decode_calls());
        engine.ask("format badge render", 4_000, 0.0).unwrap();
        decodes.push(store.edge_snapshot_decode_calls());
    }
    assert_eq!(decodes, [1; 6]);
    drop(engine);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Cold `ask_evidence_scoped` must skip `generation_edge_snapshots` decoding
/// (`edge_snapshot_decode_calls() == 0`), use path-scoped test entry symbols
/// (including inline `#[test]` symbols and files whose path contains `::`),
/// and produce byte-identical JSON to a warm snapshot handle across confidence
/// floors, scopes, missing symbol index fallback, and `TRAVERSAL_MAX_NODES`
/// hub fallback.
#[test]
fn cold_ask_evidence_skips_snapshot_decode_and_matches_warm_json() {
    let mut corpus = build_corpus();
    corpus.push(extract_file(
        "tests/test_core.py",
        "from src.api import api_entry\n\n\
         def test_api_pipeline():\n    assert api_entry(1) is not None\n",
    ));
    corpus.push(extract_file(
        "src/core.rs",
        "pub fn kernel_core() -> u32 {\n    let frobnicate_evidence = 1;\n    frobnicate_evidence\n}\n",
    ));
    corpus.push(extract_file(
        "src/Inline::Test.rs",
        "pub fn call_kernel_core() -> u32 {\n    crate::core::kernel_core()\n}\n\n\
         #[cfg(test)]\nmod tests {\n    #[test]\n    fn checks_kernel_core() {\n        crate::core::kernel_core();\n    }\n}\n",
    ));
    let (dir, db_path) = build_store("ask-evidence", &[corpus.clone(), corpus]);

    let warm = warm_store(&db_path);
    let scope_src = SymbolScope::new(&["src".to_string()], &[]).unwrap();

    for (question, scope) in [
        ("core kernel pipeline service request", None),
        ("core kernel pipeline service request", scope_src.as_ref()),
        ("frobnicate_evidence kernel_core", None),
        ("handle_request api_entry", None),
    ] {
        for min_confidence in [0.0f32, 0.5, 1.0] {
            let cold = one_question_store(&db_path);
            let cold_pack = StoreQueryEngine::new(&cold)
                .ask_evidence_scoped(question, 6_000, min_confidence, scope)
                .unwrap();
            assert_eq!(
                cold.edge_snapshot_decode_calls(),
                0,
                "cold ask_evidence_scoped({question:?}, {min_confidence}) must not decode generation_edge_snapshots"
            );

            let warm_pack = StoreQueryEngine::new(&warm)
                .ask_evidence_scoped(question, 6_000, min_confidence, scope)
                .unwrap();
            assert_eq!(
                serde_json::to_string(&cold_pack).unwrap(),
                serde_json::to_string(&warm_pack).unwrap(),
                "ask_evidence_scoped JSON parity mismatch for question={question:?} min_confidence={min_confidence}"
            );
        }
    }

    // Verify inline Rust test in a file with `::` in its path is surfaced under
    // `related_tests` on the cold path.
    {
        let cold = one_question_store(&db_path);
        let pack = StoreQueryEngine::new(&cold)
            .ask_evidence_scoped("frobnicate_evidence kernel_core", 6_000, 0.0, None)
            .unwrap();
        assert_eq!(cold.edge_snapshot_decode_calls(), 0);
        let has_inline_test = pack
            .related_tests
            .items
            .iter()
            .any(|t| t.path == "src/Inline::Test.rs")
            || pack
                .files
                .iter()
                .any(|f| f.file_path == "src/Inline::Test.rs");
        assert!(
            has_inline_test,
            "inline test file should be classified on cold path: {pack:?}"
        );
    }

    // Dropping one optional symbol index forces fallback to generation_edges()
    // and must keep byte-identical JSON.
    let baseline = {
        let cold = one_question_store(&db_path);
        let pack = StoreQueryEngine::new(&cold)
            .ask_evidence_scoped("core kernel pipeline service request", 6_000, 0.0, None)
            .unwrap();
        assert_eq!(cold.edge_snapshot_decode_calls(), 0);
        serde_json::to_string(&pack).unwrap()
    };
    drop(warm);

    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute_batch(&format!(
        "DROP INDEX {};",
        devmap_store::EDGE_FACTS_SOURCE_SYMBOL_INDEX
    ))
    .unwrap();
    drop(raw);

    let fallback_store = one_question_store(&db_path);
    let fallback_pack = StoreQueryEngine::new(&fallback_store)
        .ask_evidence_scoped("core kernel pipeline service request", 6_000, 0.0, None)
        .unwrap();
    assert_eq!(
        fallback_store.edge_snapshot_decode_calls(),
        1,
        "missing symbol index must fall back to generation_edge_snapshots"
    );
    assert_eq!(baseline, serde_json::to_string(&fallback_pack).unwrap());
    drop(fallback_store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// When `ask --evidence` hits `TRAVERSAL_MAX_NODES` on its inbound frontier,
/// `build_cold_subgraph_for_evidence` returns `Ok(None)` and falls back cleanly
/// to `generation_edges()` and `latest_test_entry_symbols()` without altering
/// `coverage_gap` or `related_tests`.
#[test]
fn cold_ask_evidence_falls_back_at_traversal_max_nodes_with_identical_json() {
    let callers = |file: usize| {
        let mut source = String::from("from big.hub import central_hub\n\n");
        for n in 0..1_300 {
            let name = (n * 7_919) % 100_003;
            source.push_str(&format!(
                "def caller_{name:06}_{file}():\n    return central_hub()\n\n"
            ));
        }
        extract_file(&format!("big/callers_{file}.py"), &source)
    };
    let mut corpus = vec![
        extract_file(
            "big/hub.py",
            "def central_hub():\n    \"\"\"Central hub dispatch.\"\"\"\n    return inner_hub()\n\n\
             def inner_hub():\n    return 1\n",
        ),
        extract_file(
            "tests/test_hub.py",
            "from big.hub import central_hub\n\ndef test_central_hub():\n    assert central_hub() == 1\n",
        ),
    ];
    corpus.extend([0, 1, 2, 3].map(callers));
    let (dir, db_path) = build_store("ask-evidence-cap", &[corpus]);

    let cold = one_question_store(&db_path);
    let cold_pack = StoreQueryEngine::new(&cold)
        .ask_evidence_scoped("central hub dispatch", 6_000, 0.0, None)
        .unwrap();
    assert_eq!(
        cold.edge_snapshot_decode_calls(),
        1,
        "frontier reaching TRAVERSAL_MAX_NODES must fall back to generation_edge_snapshots"
    );

    let warm = warm_store(&db_path);
    let warm_pack = StoreQueryEngine::new(&warm)
        .ask_evidence_scoped("central hub dispatch", 6_000, 0.0, None)
        .unwrap();
    assert_eq!(
        serde_json::to_string(&cold_pack).unwrap(),
        serde_json::to_string(&warm_pack).unwrap(),
        "ask_evidence_scoped JSON must match warm run when frontier hits TRAVERSAL_MAX_NODES"
    );

    drop(warm);
    drop(cold);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Verify the optional partial indexes on `dead_reports` (`WHERE is_exempt = 0`):
/// 1. `EXPLAIN QUERY PLAN` uses `idx_dead_reports_non_exempt_rank` for
///    `dead_symbols_page_in` and `count_dead_non_exempt_in`, and
///    `idx_dead_reports_non_exempt_file` (with no temp B-tree) for
///    `dead_symbols_for_file`.
/// 2. `dead_excluded_in` joins `generation_files` by integer `file_id` without
///    re-joining `paths` by text.
/// 3. Dropping both optional partial indexes still admits read-only opens via
///    `OPTIONAL_READ_INDEXES` and produces byte-identical JSON for `dead`,
///    `dead_symbols_for_file`, and `diagnostics --no-churn`.
/// 4. Re-opening read-write heals both dropped partial indexes automatically.
#[test]
fn dead_reports_partial_indexes_query_plans_and_json_parity() {
    let (dir, db_path) = build_store("dead-indexes", &[mixed_corpus()]);

    // 1. Inspect EXPLAIN QUERY PLAN on the direct `dead_lists`/`dead_reports` queries.
    {
        let raw = rusqlite::Connection::open(&db_path).unwrap();
        let explain = |sql: &str| -> Vec<String> {
            raw.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap()
                .query_map([], |row| row.get::<_, String>(3))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };

        let page_plan = explain(
            "SELECT d.symbol_name, sub.file_path, d.confidence, d.is_exempt,
                    (SELECT t.text FROM dead_labels t WHERE t.id = d.exemption_reason_id),
                    d.evidence_sites,
                    (SELECT t.text FROM dead_labels t WHERE t.id = d.evidence_path_id),
                    d.evidence_byte,
                    (SELECT t.text FROM dead_labels t WHERE t.id = d.test_reachability_id),
                    d.test_caller_count
             FROM (
                 SELECT d.list_id, d.ordinal, p.path AS file_path
                 FROM dead_lists l
                 JOIN dead_reports d ON d.list_id = l.list_id
                 LEFT JOIN paths p ON p.id = d.file_id
                 WHERE l.generation_id = 1 AND d.is_exempt = 0
                 ORDER BY d.confidence DESC, p.path, d.symbol_name, d.ordinal
                 LIMIT 50
             ) sub
             JOIN dead_reports d ON d.list_id = sub.list_id AND d.ordinal = sub.ordinal",
        );
        let uses_non_exempt_partial_covering = |plan: &[String]| {
            plan.iter().any(|step| {
                step.contains("COVERING INDEX")
                    && (step.contains(devmap_store::DEAD_REPORTS_NON_EXEMPT_RANK_INDEX)
                        || step.contains(devmap_store::DEAD_REPORTS_NON_EXEMPT_FILE_INDEX))
            })
        };
        assert!(
            uses_non_exempt_partial_covering(&page_plan),
            "dead_symbols_page_in must use a non-exempt partial covering index: {page_plan:#?}"
        );

        let count_plan = explain(
            "SELECT COUNT(*)
             FROM dead_lists l
             JOIN dead_reports d ON d.list_id = l.list_id
             WHERE l.generation_id = 1 AND d.is_exempt = 0",
        );
        assert!(
            uses_non_exempt_partial_covering(&count_plan),
            "count_dead_non_exempt_in must use a non-exempt partial covering index: {count_plan:#?}"
        );

        let file_plan = explain(
            "SELECT d.symbol_name, sub.file_path, d.confidence, d.is_exempt,
                    (SELECT t.text FROM dead_labels t WHERE t.id = d.exemption_reason_id),
                    d.evidence_sites,
                    (SELECT t.text FROM dead_labels t WHERE t.id = d.evidence_path_id),
                    d.evidence_byte,
                    (SELECT t.text FROM dead_labels t WHERE t.id = d.test_reachability_id),
                    d.test_caller_count
             FROM (
                 SELECT d.list_id, d.ordinal, p.path AS file_path
                 FROM dead_lists l
                 JOIN paths p ON p.path = 'jobs/run.py'
                 JOIN dead_reports d ON d.list_id = l.list_id AND d.file_id = p.id
                 WHERE l.generation_id = 1 AND d.is_exempt = 0
                 ORDER BY d.confidence DESC, d.symbol_name, d.ordinal
                 LIMIT 20
             ) sub
             JOIN dead_reports d ON d.list_id = sub.list_id AND d.ordinal = sub.ordinal",
        );
        assert!(
            file_plan
                .iter()
                .any(|step| step.contains(devmap_store::DEAD_REPORTS_NON_EXEMPT_FILE_INDEX)),
            "dead_symbols_for_file must use idx_dead_reports_non_exempt_file: {file_plan:#?}"
        );
        assert!(
            !file_plan
                .iter()
                .any(|step| step.contains("USE TEMP B-TREE FOR ORDER BY")),
            "dead_symbols_for_file must not require a temp B-tree for ORDER BY: {file_plan:#?}"
        );

        let excluded_plan = explain(
            "SELECT sub.language,
                    (SELECT t.text FROM dead_labels t WHERE t.id = sub.exemption_reason_id),
                    sub.cnt
             FROM (
                 SELECT COALESCE(f.language, '') AS language,
                        d.exemption_reason_id    AS exemption_reason_id,
                        COUNT(*)                 AS cnt
                 FROM dead_lists l
                 JOIN dead_reports d ON d.list_id = l.list_id
                 LEFT JOIN generation_files f
                        ON f.generation_id = l.generation_id AND f.file_id = d.file_id
                 WHERE l.generation_id = 1 AND d.is_exempt = 1
                 GROUP BY 1, 2
             ) sub",
        );
        assert!(
            !excluded_plan.iter().any(|step| step.contains("paths")),
            "unfiltered dead_excluded_in must not join paths: {excluded_plan:#?}"
        );
    }

    // 2. Capture indexed JSON baselines for dead, dead_symbols_for_file, and diagnostics.
    let diag_opts = devmap_query::engine::DiagnosticsOptions {
        include_churn: false,
        ..Default::default()
    };
    let capture = |store: &Store| {
        let engine = StoreQueryEngine::new(store);
        let dead = serde_json::to_string(&engine.dead_symbols(devmap_query::Budget::DEAD).unwrap())
            .unwrap();
        let filter =
            devmap_query::NameQueryFilter::new(&["jobs".to_string()], &["python".to_string()], &[])
                .unwrap();
        let dead_filtered = serde_json::to_string(
            &engine
                .dead_symbols_filtered(devmap_query::Budget::DEAD, filter.as_ref(), 0.0)
                .unwrap(),
        )
        .unwrap();
        let dead_for_file =
            serde_json::to_string(&store.dead_symbols_for_file("jobs/run.py", 20).unwrap())
                .unwrap();
        let diagnostics = serde_json::to_string(
            &engine
                .diagnostics_with_options(devmap_query::Budget::DIAGNOSTICS, &diag_opts)
                .unwrap(),
        )
        .unwrap();
        (dead, dead_filtered, dead_for_file, diagnostics)
    };

    let indexed_store = Store::open_read_only(&db_path).unwrap();
    let indexed = capture(&indexed_store);
    drop(indexed_store);

    // 3. Drop both optional partial indexes to simulate an existing Schema 48/49 store.
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    raw.execute_batch(&format!(
        "DROP INDEX {}; DROP INDEX {};",
        devmap_store::DEAD_REPORTS_NON_EXEMPT_RANK_INDEX,
        devmap_store::DEAD_REPORTS_NON_EXEMPT_FILE_INDEX,
    ))
    .unwrap();
    drop(raw);

    let unindexed_store = Store::open_read_only(&db_path).unwrap();
    let unindexed = capture(&unindexed_store);
    assert_eq!(indexed.0, unindexed.0, "dead JSON mismatch");
    assert_eq!(indexed.1, unindexed.1, "dead filtered JSON mismatch");
    assert_eq!(
        indexed.2, unindexed.2,
        "dead_symbols_for_file JSON mismatch"
    );
    assert_eq!(indexed.3, unindexed.3, "diagnostics JSON mismatch");
    drop(unindexed_store);

    // 4. Writer open heals both dropped partial indexes without bumping schema version.
    let healed = Store::open(&db_path).unwrap();
    drop(healed);
    let raw = rusqlite::Connection::open(&db_path).unwrap();
    for idx in [
        devmap_store::DEAD_REPORTS_NON_EXEMPT_RANK_INDEX,
        devmap_store::DEAD_REPORTS_NON_EXEMPT_FILE_INDEX,
    ] {
        let count: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [idx],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "writer open must heal optional index {idx}");
    }
    drop(raw);
    std::fs::remove_dir_all(dir).unwrap();
}
