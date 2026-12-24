//! Adversarial coverage for `devmap ask`.
//!
//! Locks the behaviours section 3 of the graft plan requires: empty query,
//! a query that matches every name, a call-graph cycle, cancel mid-iteration,
//! and a seed set whose only call edges are speculative (empty at the default
//! floor, with an explicit withheld line).

use crate::common;

use std::collections::HashSet;
use std::sync::Arc;

use devmap_extract::extract_file;
use devmap_extract::model::{Confidence, Extraction};
use devmap_query::ask::{call_adjacency, confidence_fallback_reason};
use devmap_query::{Cancel, StoreQueryEngine, ASK_DEFAULT_MIN_CONFIDENCE};
use devmap_resolve::Resolver;
use devmap_store::{GenerationWriteOpts, Store};

fn store_of(files: &[(&str, &str)]) -> Store {
    let extractions: Vec<Extraction> = files
        .iter()
        .map(|(path, source)| extract_file(path, source))
        .collect();
    store_of_extractions(extractions)
}

fn store_of_extractions(extractions: Vec<Extraction>) -> Store {
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let mut resolution = resolver.resolve_all(&extractions).unwrap();
    // Ambiguous sites are ledger-only (S2); the speculative edges these
    // fixtures exercise come from a language server's dispatch set.
    common::dispatch_ambiguous_sites(&mut resolution);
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

fn ask(
    store: &Store,
    query: &str,
    min_confidence: f32,
) -> devmap_query::Response<devmap_query::SymbolHit> {
    StoreQueryEngine::new(store)
        .ask(query, 10_000, min_confidence)
        .unwrap()
}

/// Two `cache_*` seeds that only call an ambiguous `shared` name.
///
/// A language-server dispatch set records speculative Calls edges from each seed to both
/// `shared` definitions. At the deterministic floor those edges are excluded,
/// so ask must return empty with the withheld line rather than the TF-IDF
/// seeds.
fn speculative_seed_store() -> Store {
    store_of(&[
        ("a.py", "def cache_alpha():\n    shared()\n"),
        ("b.py", "def cache_beta():\n    shared()\n"),
        ("c1.py", "def shared():\n    return 1\n"),
        ("c2.py", "def shared():\n    return 2\n"),
    ])
}

#[test]
fn an_empty_query_returns_nothing() {
    let store = store_of(&[("a.py", "def cache_llm_reply():\n    return 1\n")]);
    let response = ask(&store, "", ASK_DEFAULT_MIN_CONFIDENCE);
    assert_eq!(response.total, 0, "{response:?}");
    assert!(response.items.is_empty());
    assert!(!response.truncated);
}

#[test]
fn no_shared_terms_is_empty_not_the_whole_corpus() {
    let store = store_of(&[
        ("a.py", "def alpha():\n    return 1\n"),
        ("b.py", "def beta():\n    return 2\n"),
    ]);
    let response = ask(&store, "zebra quokka", ASK_DEFAULT_MIN_CONFIDENCE);
    assert_eq!(response.total, 0, "{response:?}");
    assert!(response.items.is_empty());
    let gap = response.walk_incomplete.as_deref().unwrap_or("");
    assert!(
        gap.contains("no name or docstring shared a term"),
        "empty ask must say why, got {gap:?}"
    );
}

#[test]
fn a_query_that_matches_every_name_still_budgets() {
    // Every symbol name carries `handler`, so TF-IDF seeds the whole corpus.
    // A tiny budget must truncate rather than materialise every hit.
    let files: Vec<(String, String)> = (0..40)
        .map(|i| {
            (
                format!("m{i}.py"),
                format!("def handler_{i}():\n    return {i}\n"),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let store = store_of(&borrowed);
    let response = StoreQueryEngine::new(&store)
        .ask("handler", 80, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();
    assert!(
        response.total >= 40,
        "every handler_* must seed: total={}",
        response.total
    );
    assert!(
        response.truncated,
        "a budget that cannot show every seed must set truncated: {response:?}"
    );
    assert!(response.hidden > 0, "{response:?}");
}

#[test]
fn a_call_cycle_does_not_hang_the_rerank() {
    let store = store_of(&[(
        "cycle.py",
        "def ping():\n    return pong()\n\ndef pong():\n    return ping()\n",
    )]);
    let response = ask(&store, "ping pong", ASK_DEFAULT_MIN_CONFIDENCE);
    assert!(
        response.total >= 2,
        "both ends of the cycle should seed: {response:?}"
    );
}

#[test]
fn cancel_mid_iteration_refuses_instead_of_answering() {
    let store = store_of(&[(
        "a.py",
        "def cache_write():\n    return 1\n\ndef cache_read():\n    return cache_write()\n",
    )]);
    let cancel = Cancel::new();
    cancel.cancel();
    let error = StoreQueryEngine::new(&store)
        .with_cancel(cancel)
        .ask("cache", 10_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .expect_err("a cancelled ask must refuse");
    let message = format!("{error:#}").to_lowercase();
    assert!(
        message.contains("cancel"),
        "refusal must name cancellation, got {message}"
    );
}

#[test]
fn speculative_only_seeds_are_withheld_at_the_default_floor() {
    let store = speculative_seed_store();

    // Control: name TF-IDF still finds the seeds.
    let semantic = StoreQueryEngine::new(&store)
        .search_semantic("cache", 10_000)
        .unwrap();
    assert!(
        semantic.total >= 2,
        "control: name TF-IDF must seed cache_*: {semantic:?}"
    );

    // Precondition: the only call edges touching those seeds are below the
    // deterministic floor. If the resolver ever starts binding them, this
    // fixture stops proving the withheld path and must be rebuilt.
    let edges = store.generation_edges().unwrap().expect("edges");
    let seed_names: HashSet<&str> = ["a.py::cache_alpha", "b.py::cache_beta"]
        .into_iter()
        .collect();
    let mut any = false;
    let mut admitted = false;
    for id in 0..edges.len() as u32 {
        if edges.kind(id) != devmap_extract::model::EdgeKind::Calls {
            continue;
        }
        let touches = seed_names.contains(edges.source_symbol(id))
            || seed_names.contains(edges.target_symbol(id));
        if !touches {
            continue;
        }
        any = true;
        if edges.admits(id, ASK_DEFAULT_MIN_CONFIDENCE) {
            admitted = true;
        }
    }
    assert!(
        any && !admitted,
        "fixture must expose speculative-only edges on the seeds; any={any} admitted={admitted}"
    );

    let at_default = ask(&store, "cache", ASK_DEFAULT_MIN_CONFIDENCE);
    assert!(
        at_default.total >= 2,
        "default floor must return lexical seed hits instead of withholding the full response: {at_default:?}"
    );
    let names_at_default: HashSet<&str> = at_default
        .items
        .iter()
        .map(|hit| hit.symbol_name.as_str())
        .collect();
    assert!(
        names_at_default.contains("cache_alpha") && names_at_default.contains("cache_beta"),
        "lexical seeds must be returned: {names_at_default:?}"
    );
    assert!(
        !names_at_default.contains("shared"),
        "speculative sub-1.0 callees must remain excluded from PPR: {names_at_default:?}"
    );
    let gap = at_default.walk_incomplete.as_deref().unwrap_or("");
    assert!(
        gap.contains("below the confidence floor") || gap.contains(&confidence_fallback_reason()),
        "must attach a confidence fallback honesty caveat: {gap:?}"
    );

    // Lowering the floor re-admits the edges and returns the seeds without the fallback caveat.
    let lowered = ask(&store, "cache", Confidence::SPECULATIVE.0);
    assert!(
        lowered.total >= 2,
        "lowering min_confidence must return the seeds: {lowered:?}"
    );
    let lowered_gap = lowered.walk_incomplete.as_deref().unwrap_or("");
    assert!(
        !lowered_gap.contains(&confidence_fallback_reason()),
        "lowering min_confidence should run PPR without confidence fallback caveat: {lowered_gap:?}"
    );
}

#[test]
fn docstring_terms_seed_when_present() {
    let mut extraction = extract_file("doc.py", "def obscure_name():\n    return 1\n");
    for symbol in &mut extraction.symbols {
        if symbol.name == "obscure_name" {
            symbol.docstring = Some("evicts stale llm cache entries".into());
        }
    }
    let store = store_of_extractions(vec![extraction]);
    let by_doc = ask(&store, "llm cache eviction", ASK_DEFAULT_MIN_CONFIDENCE);
    assert!(
        by_doc.total >= 1,
        "docstring terms must seed when present: {by_doc:?}"
    );
    assert!(
        by_doc
            .items
            .iter()
            .any(|hit| hit.symbol_name == "obscure_name"),
        "{by_doc:?}"
    );

    // Names-only semantic search must stay names-only.
    let semantic = StoreQueryEngine::new(&store)
        .search_semantic("llm cache eviction", 10_000)
        .unwrap();
    assert_eq!(
        semantic.total, 0,
        "search_semantic must remain names-only; got {semantic:?}"
    );
}

/// Relevance first, centrality second.
///
/// The re-rank once ordered seeds by PageRank mass alone, so a symbol matching
/// one query term but called from everywhere outranked the one symbol that
/// matched the question. On a polyglot repository that is a language bias: the
/// language with the densest resolved call graph wins every query. Asked about
/// "stale async state update" in a React frontend, `ask` answered with Go
/// structs called `RuntimeStateStore`.
#[test]
fn a_central_single_term_match_does_not_outrank_the_match_for_the_question() {
    let mut files: Vec<(String, String)> = vec![
        (
            "guard.py".into(),
            "def guard_stale_async_update():\n    return 1\n".into(),
        ),
        (
            "store.py".into(),
            "class RuntimeStateStore:\n    pass\n".into(),
        ),
    ];
    for i in 0..30 {
        files.push((
            format!("reader{i}.py"),
            format!(
                "from store import RuntimeStateStore\n\n\
                 def state_reader_{i}():\n    return RuntimeStateStore()\n"
            ),
        ));
    }
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    let store = store_of(&borrowed);
    let response = ask(
        &store,
        "stale async state update after unmount",
        ASK_DEFAULT_MIN_CONFIDENCE,
    );
    let first = response.items.first().map(|hit| hit.symbol_name.as_str());
    assert_eq!(
        first,
        Some("guard_stale_async_update"),
        "three matched terms outrank one, however central: {:?}",
        response
            .items
            .iter()
            .map(|hit| (&hit.symbol_name, hit.score))
            .collect::<Vec<_>>()
    );
    // Answered: one hit covers three of the five terms. `walk_incomplete` is
    // counted by the session ledger as a health signal, so a question with one
    // unfamiliar word (`unmount`) and a real answer must not raise it.
    assert_eq!(response.walk_incomplete, None, "{response:?}");
}

/// When most of what was asked appears nowhere in the index, the answer names
/// those terms: the behaviour lives in bodies, which this index does not hold.
#[test]
fn a_question_made_mostly_of_unindexed_words_names_them() {
    let store = store_of(&[
        ("a.py", "def guard_stale_reads():\n    return 1\n"),
        ("b.py", "def other():\n    return 2\n"),
    ]);
    let response = ask(
        &store,
        "stale closure after unmount cleanup",
        ASK_DEFAULT_MIN_CONFIDENCE,
    );
    let note = response.walk_incomplete.as_deref().unwrap_or("");
    for term in ["closure", "unmount", "cleanup"] {
        assert!(note.contains(term), "{term} missing from {note:?}");
    }
}

/// When no hit covers more than one of the question's terms, the answer says
/// so. A ranked page of single-word coincidences is otherwise
/// indistinguishable from a page of answers.
#[test]
fn a_page_of_single_term_coincidences_is_labelled_weak() {
    let store = store_of(&[
        ("a.py", "def stale_after():\n    return 1\n"),
        ("b.py", "def state_store():\n    return 2\n"),
        ("c.py", "def update_row():\n    return 3\n"),
    ]);
    let response = ask(
        &store,
        "stale async state update in components",
        ASK_DEFAULT_MIN_CONFIDENCE,
    );
    assert!(response.total >= 1, "{response:?}");
    let note = response.walk_incomplete.as_deref().unwrap_or("");
    assert!(
        note.contains("weak match"),
        "every hit matched one term of a multi-term question: {note:?}"
    );

    // And the same disclosure on the names-only surface.
    let semantic = StoreQueryEngine::new(&store)
        .search_semantic("stale async state update in components", 10_000)
        .unwrap();
    let note = semantic.walk_incomplete.as_deref().unwrap_or("");
    assert!(note.contains("weak match"), "{note:?}");
}

/// The control: a hit that covers the question is not labelled weak.
#[test]
fn a_hit_covering_the_question_is_not_labelled_weak() {
    let store = store_of(&[
        ("a.py", "def guard_stale_async_update():\n    return 1\n"),
        ("b.py", "def state_store():\n    return 2\n"),
    ]);
    let response = ask(&store, "stale async update", ASK_DEFAULT_MIN_CONFIDENCE);
    let note = response.walk_incomplete.as_deref().unwrap_or("");
    assert!(!note.contains("weak match"), "{note:?}");
    assert!(!note.contains("contains none of"), "{note:?}");
}

#[test]
fn call_adjacency_excludes_edges_below_the_floor() {
    let index = devmap_store::GenerationEdges::build(
        Arc::new(vec![devmap_store::StoredEdge {
            source_file: "spec.py".into(),
            target_file: "spec.py".into(),
            source_symbol: "spec.py::cache_alpha".into(),
            target_symbol: "spec.py::cache_beta".into(),
            edge_kind: "Calls".into(),
            confidence: Confidence::SPECULATIVE.0,
            resolution: Some("AmbiguousGlobal".into()),
        }]),
        None,
    )
    .unwrap();
    let nodes = vec!["spec.py::cache_alpha".into(), "spec.py::cache_beta".into()];
    let seeds: HashSet<&str> = ["spec.py::cache_alpha", "spec.py::cache_beta"]
        .into_iter()
        .collect();
    let (_outbound, any, admitted) =
        call_adjacency(&index, &nodes, &seeds, ASK_DEFAULT_MIN_CONFIDENCE);
    assert!(any && !admitted);
    let (_outbound, any, admitted) =
        call_adjacency(&index, &nodes, &seeds, Confidence::SPECULATIVE.0);
    assert!(any && admitted);
}

/// The ScholarLM shape, measured 2026-10-07: "where does the Go backend decode
/// seeded papers" ranked `decodeSearchPapers` 44th, behind `AsOptionalString`,
/// `WriteErrorCtx` and `firstNonEmpty`.
///
/// Two causes. "Go" and "backend" match the *path* of every Go symbol, so
/// almost the whole backend became a seed; and the order was personalized
/// PageRank alone, so a helper every seed calls collected the mass of all of
/// them and outranked the one symbol whose name says what was asked. The words
/// "where", "does" and "the" also became query terms, seeding any symbol that
/// happened to contain one.
fn hub_store() -> Store {
    let mut files: Vec<(String, String)> = vec![
        (
            "backend/go_orchestrator/internal/api/full_paper_routes.go".into(),
            "package api\n\nfunc decodeSearchPapers(value any) []string {\n\treturn nil\n}\n"
                .into(),
        ),
        (
            "backend/go_orchestrator/internal/util/journal.go".into(),
            "package util\n\nfunc AsOptionalString(value any) string {\n\treturn \"\"\n}\n".into(),
        ),
        (
            // Shares only the word "where" with the question.
            "web/sql/clause.ts".into(),
            "export function whereClause(): string {\n  return '';\n}\n".into(),
        ),
    ];
    for index in 0..40 {
        files.push((
            format!("backend/go_orchestrator/internal/handlers/h{index}.go"),
            format!(
                "package handlers\n\nimport \"scholarlm/backend/go_orchestrator/internal/util\"\n\n\
                 func Handler{index}() string {{\n\treturn util.AsOptionalString({index})\n}}\n"
            ),
        ));
    }
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    store_of(&borrowed)
}

#[test]
fn a_name_that_says_what_was_asked_outranks_a_hub_the_seeds_call() {
    let store = hub_store();
    let hits = ask(
        &store,
        "where does the Go backend decode seeded papers",
        0.0,
    );
    let names: Vec<&str> = hits
        .items
        .iter()
        .map(|hit| hit.symbol_name.as_str())
        .collect();
    assert_eq!(
        names.first().copied(),
        Some("decodeSearchPapers"),
        "ranked: {names:?}"
    );
}

#[test]
fn question_words_do_not_seed_symbols() {
    let store = hub_store();
    let hits = ask(
        &store,
        "where does the Go backend decode seeded papers",
        0.0,
    );
    assert!(
        hits.items
            .iter()
            .all(|hit| hit.symbol_name != "whereClause"),
        "`where` is a question word here, not a term: {:?}",
        hits.items
            .iter()
            .map(|hit| hit.symbol_name.as_str())
            .collect::<Vec<_>>()
    );
}

/// The code a question describes, and a test named for that behaviour.
///
/// The test's name shares four of the question's terms (`redact`, `values`,
/// `overlap`, `fragment`); the implementation's shares two. Ranked on score
/// alone, the test took the head of the page and a tight budget cut the
/// implementation off: test files took list slots ahead of the fix site on
/// seven of ten bug reports (`benchmarks/agenttokens/PREREG.md`, "Ranking
/// fix").
///
/// `test_path` puts the test under a test path; otherwise it sits in a plain
/// module, where only the runner invoking it makes it a test.
fn behaviour_named_test_store(test_path: bool) -> Store {
    let test = "from app.redact import redact_values\n\n\n\
                def test_redact_values_overlap_leaves_no_fragment():\n    \
                assert redact_values('a', ['a']) == 'a'\n";
    store_of(&[
        (
            "app/redact.py",
            "def redact_values(text, values):\n    return text\n",
        ),
        (
            if test_path {
                "tests/test_redact.py"
            } else {
                "app/checks.py"
            },
            test,
        ),
    ])
}

const BEHAVIOUR_QUESTION: &str = "why do redact values overlap and leave a fragment";
const BEHAVIOUR_TEST: &str = "test_redact_values_overlap_leaves_no_fragment";

fn names(response: &devmap_query::Response<devmap_query::SymbolHit>) -> Vec<&str> {
    response
        .items
        .iter()
        .map(|hit| hit.symbol_name.as_str())
        .collect()
}

#[test]
fn plain_ask_keeps_a_better_named_test_in_its_score_place() {
    // Plain `ask` has no related-test channel, so moving tests down would
    // let the budget drop them unnamed: it keeps blended score order. This is
    // also the fixture's precondition: on score the test is the better match.
    for test_path in [true, false] {
        let store = behaviour_named_test_store(test_path);
        let response = ask(&store, BEHAVIOUR_QUESTION, ASK_DEFAULT_MIN_CONFIDENCE);
        let order = names(&response);
        assert_eq!(
            order.first(),
            Some(&BEHAVIOUR_TEST),
            "test_path={test_path}: {order:?}"
        );
        assert!(order.contains(&"redact_values"), "{order:?}");
    }
}

#[test]
fn the_evidence_pack_puts_the_code_a_question_describes_before_the_test_named_for_it() {
    for test_path in [true, false] {
        let store = behaviour_named_test_store(test_path);
        let test_file = if test_path {
            "tests/test_redact.py"
        } else {
            "app/checks.py"
        };
        let pack = StoreQueryEngine::new(&store)
            .ask_evidence(BEHAVIOUR_QUESTION, 10_000, ASK_DEFAULT_MIN_CONFIDENCE)
            .unwrap();
        let files: Vec<&str> = pack.files.iter().map(|f| f.file_path.as_str()).collect();
        assert_eq!(
            files.first(),
            Some(&"app/redact.py"),
            "test_path={test_path}: {pack:#?}"
        );
        assert!(
            files.contains(&test_file)
                || pack
                    .related_tests
                    .items
                    .iter()
                    .any(|test| test.path == test_file),
            "a test is moved down, not dropped (test_path={test_path}): {pack:#?}"
        );
    }
}

#[test]
fn an_evidence_budget_that_fits_one_hit_spends_it_on_the_implementation() {
    let store = behaviour_named_test_store(true);
    let engine = StoreQueryEngine::new(&store);
    let first = (1..=4_000u32)
        .map(|budget| {
            engine
                .ask_evidence(BEHAVIOUR_QUESTION, budget, ASK_DEFAULT_MIN_CONFIDENCE)
                .unwrap()
        })
        .find(|pack| pack.shown >= 1)
        .expect("some budget up to 4000 shows a hit");
    assert_eq!(first.shown, 1, "{first:#?}");
    assert_eq!(first.files[0].file_path, "app/redact.py", "{first:#?}");
    assert!(first.truncated, "the test was cut, and says so: {first:#?}");
}

#[test]
fn stacked_worktree_delta_merges_added_and_modified_docstrings_with_base_ask_fts() {
    let dir = std::env::temp_dir().join(format!(
        "devmap-ask-stacked-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let base_repo = dir.join("base");
    let lane_repo = dir.join("lane");
    std::fs::create_dir_all(&base_repo).unwrap();

    let git = |cwd: &std::path::Path, args: &[&str]| -> String {
        let out = std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };

    // Base files
    std::fs::write(
        base_repo.join("keep.py"),
        "def keep_base_handler():\n    \"\"\"handles base quantum routing\"\"\"\n    return 1\n",
    )
    .unwrap();
    std::fs::write(
        base_repo.join("edit.py"),
        "def old_removed_symbol():\n    \"\"\"obsolete legacy wording\"\"\"\n    return 2\n",
    )
    .unwrap();
    std::fs::write(base_repo.join(".gitignore"), ".devmap/\n.devcouncil/\n").unwrap();
    git(&base_repo, &["init", "-b", "main"]);
    git(&base_repo, &["add", "."]);
    git(&base_repo, &["commit", "-m", "initial"]);

    // Build base store
    let base_db = devmap_extract::paths::store_path(&base_repo);
    std::fs::create_dir_all(base_db.parent().unwrap()).unwrap();
    let mut extractions: Vec<Extraction> = ["keep.py", "edit.py"]
        .iter()
        .map(|p| extract_file(p, &std::fs::read_to_string(base_repo.join(p)).unwrap()))
        .collect();
    for ext in &mut extractions {
        for sym in &mut ext.symbols {
            if sym.name == "keep_base_handler" {
                sym.docstring = Some("handles base quantum routing".to_string());
            } else if sym.name == "old_removed_symbol" {
                sym.docstring = Some("obsolete legacy wording".to_string());
            }
        }
    }
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let base_store = Store::open(&base_db).unwrap();
    base_store
        .bind_repo_root(&base_repo.canonicalize().unwrap())
        .unwrap();
    let head = git(&base_repo, &["rev-parse", "HEAD"]);
    base_store
        .save_generation_with_metadata(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts::default(),
            &head,
        )
        .unwrap();
    let _ = base_store.write_latest_csr_sidecar().unwrap();
    drop(base_store);

    // Create a git worktree lane and provision stacked store over base
    git(
        &base_repo,
        &["worktree", "add", "-b", "lane", lane_repo.to_str().unwrap()],
    );
    devmap_query::provision_stacked_worktree(&base_repo, &lane_repo).unwrap();

    // Modify edit.py in the lane with a new symbol
    std::fs::write(
        lane_repo.join("edit.py"),
        "def dispatch_nebula_telemetry():\n    return 3\n",
    )
    .unwrap();
    let mut stacked = devmap_query::StackedStore::open(&lane_repo).unwrap();
    stacked.sync_worktree().unwrap();

    let engine = StoreQueryEngine::new(stacked.base_store()).with_stacked(Some(&stacked));

    // 1. Delta symbol is found
    let delta_hits = engine
        .ask("nebula telemetry", 10_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();
    assert!(
        delta_hits
            .items
            .iter()
            .any(|h| h.symbol_name == "dispatch_nebula_telemetry"),
        "delta symbol must be found: {delta_hits:?}"
    );

    // 2. Unmodified base docstring/symbol is still found
    let base_hits = engine
        .ask("quantum routing", 10_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();
    assert!(
        base_hits
            .items
            .iter()
            .any(|h| h.symbol_name == "keep_base_handler"),
        "base symbol/docstring must be found: {base_hits:?}"
    );

    // 3. Replaced base symbol/docstring is tombstoned and excluded
    let stale_hits = engine
        .ask(
            "obsolete legacy wording",
            10_000,
            ASK_DEFAULT_MIN_CONFIDENCE,
        )
        .unwrap();
    assert!(
        stale_hits.items.is_empty(),
        "modified base file's old docstring must be excluded: {stale_hits:?}"
    );

    // 4. Semantic search over stacked worktree: names-only, delta-aware, and kind-filtered.
    let sem_delta = engine.search_semantic("nebula telemetry", 10_000).unwrap();
    assert!(
        sem_delta
            .items
            .iter()
            .any(|h| h.symbol_name == "dispatch_nebula_telemetry"),
        "stacked semantic search must find delta symbol by name: {sem_delta:?}"
    );
    let sem_base_doc_only = engine.search_semantic("quantum routing", 10_000).unwrap();
    assert_eq!(
        sem_base_doc_only.total, 0,
        "stacked semantic search must stay names-only for base docstrings: {sem_base_doc_only:?}"
    );
    let sem_removed = engine
        .search_semantic("old removed symbol", 10_000)
        .unwrap();
    assert!(
        sem_removed
            .items
            .iter()
            .all(|h| h.symbol_name != "old_removed_symbol"),
        "modified base file's replaced symbol must be excluded: {sem_removed:?}"
    );
    let sem_fn_only = engine
        .search_semantic_filtered("nebula", 10_000, None, &["Function".to_string()])
        .unwrap();
    assert_eq!(sem_fn_only.total, 1);
    assert_eq!(
        sem_fn_only.scope.as_ref().unwrap().kinds,
        vec!["Function".to_string()]
    );
    let missing_kind_err = engine
        .search_semantic_filtered("nebula", 10_000, None, &["Interface".to_string()])
        .expect_err("missing kind in stacked store must refuse");
    assert!(
        missing_kind_err.to_string().contains("Interface"),
        "refusal must name missing kind: {missing_kind_err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_semantic_filtered_enforces_kinds_scope_counts_coverage_and_empty_tokens() {
    let mut ext_a = extract_file(
        "service/cache.py",
        "class CacheManager:\n    pass\n\ndef cache_evict():\n    return 1\n",
    );
    for sym in &mut ext_a.symbols {
        if sym.name == "cache_evict" {
            sym.docstring = Some("doconly_unindexed_prose".to_string());
        }
    }
    let ext_b = extract_file(
        "other/worker.py",
        "class CacheWorker:\n    pass\n\ndef state_store():\n    return 2\n",
    );
    let store = store_of_extractions(vec![ext_a, ext_b]);
    let engine = StoreQueryEngine::new(&store);

    // 1. Kind-only filter sets ScopeReport with accurate counts.
    let classes = engine
        .search_semantic_filtered("cache", 10_000, None, &["Class".to_string()])
        .unwrap();
    assert_eq!(classes.total, 2);
    assert!(classes.items.iter().all(|h| h.kind == "Class"));
    let report = classes.scope.expect("kind-only filter must set scope");
    assert_eq!(report.kinds, vec!["Class".to_string()]);
    assert_eq!(report.symbols, 2);
    assert_eq!(report.files, 2);

    // 2. Path + kind filter narrows further and preserves exact missing_kind_message refusal.
    let service_scope = devmap_query::SymbolScope::new(&["service".to_string()], &[]).unwrap();
    let scoped_classes = engine
        .search_semantic_filtered(
            "cache",
            10_000,
            service_scope.as_ref(),
            &["Class".to_string()],
        )
        .unwrap();
    assert_eq!(scoped_classes.total, 1);
    assert_eq!(scoped_classes.items[0].symbol_name, "CacheManager");
    assert_eq!(scoped_classes.scope.as_ref().unwrap().symbols, 1);

    let missing_err = engine
        .search_semantic_filtered(
            "cache",
            10_000,
            service_scope.as_ref(),
            &["Struct".to_string()],
        )
        .expect_err("absent kind must refuse");
    assert!(
        missing_err.to_string().contains("Struct"),
        "expected missing_kind_message, got: {missing_err}"
    );

    // 3. Single-character and punctuation-only queries tokenize to empty cleanly.
    for q in ["x", "!!!", "   "] {
        let res = engine.search_semantic(q, 10_000).unwrap();
        assert_eq!(res.total, 0, "query {q:?} must return 0 matches: {res:?}");
        assert!(res.items.is_empty());
    }

    // 4. Coverage note reflects names-only vocabulary (docstring-only terms are absent).
    let with_doc_term = engine
        .search_semantic("cache doconly unindexed prose", 10_000)
        .unwrap();
    assert!(with_doc_term.total >= 1);
    let note = with_doc_term.walk_incomplete.as_deref().unwrap_or("");
    assert!(
        note.contains("doconly"),
        "docstring-only term must be reported absent in names-only semantic search: {note:?}"
    );
}

#[test]
fn body_tokens_retrieve_literals_and_error_messages_while_semantic_stays_names_only() {
    let store = store_of(&[
        (
            "config/loader.py",
            "def load_settings(path):\n    filename = 'clouds.yaml'\n    if not path:\n        raise RuntimeError('connection refused while authenticating')\n    return filename\n",
        ),
        (
            "build/wrapper.py",
            "def detect_tool(root):\n    marker = '.mvn/wrapper'\n    return root + marker\n",
        ),
        (
            "unrelated.py",
            "def compute_sum(a, b):\n    return a + b\n",
        ),
    ]);

    let clouds = ask(&store, "clouds.yaml", ASK_DEFAULT_MIN_CONFIDENCE);
    assert!(
        clouds
            .items
            .iter()
            .any(|h| h.symbol_name == "load_settings"),
        "body-only literal clouds.yaml must retrieve load_settings: {clouds:?}"
    );

    let err_msg = ask(
        &store,
        "connection refused while authenticating",
        ASK_DEFAULT_MIN_CONFIDENCE,
    );
    assert!(
        err_msg
            .items
            .iter()
            .any(|h| h.symbol_name == "load_settings"),
        "body-only error message must retrieve load_settings: {err_msg:?}"
    );

    let mvn = ask(&store, ".mvn wrapper", ASK_DEFAULT_MIN_CONFIDENCE);
    assert!(
        mvn.items.iter().any(|h| h.symbol_name == "detect_tool"),
        "body-only config path .mvn/wrapper must retrieve detect_tool: {mvn:?}"
    );

    // `search_semantic` must remain names-only and NOT match body-only literals.
    let semantic = StoreQueryEngine::new(&store)
        .search_semantic("clouds.yaml", 10_000)
        .unwrap();
    assert_eq!(
        semantic.total, 0,
        "search_semantic must remain names-only for body literals: {semantic:?}"
    );
}

#[test]
fn bidirectional_ppr_promotes_deterministic_callers_and_callees_without_speculative_edges() {
    let store = store_of(&[
        (
            "caller.py",
            "from core import quantum_seed_dispatch\n\n\
             def orchestrate_pipeline():\n    return quantum_seed_dispatch()\n",
        ),
        (
            "core.py",
            "from sink import finalize_output\n\n\
             def quantum_seed_dispatch():\n    return finalize_output()\n",
        ),
        ("sink.py", "def finalize_output():\n    return 42\n"),
        ("unrelated.py", "def idle_worker():\n    return 0\n"),
    ]);

    // Query matches only `quantum_seed_dispatch`; neither `orchestrate_pipeline`
    // (deterministic caller) nor `finalize_output` (deterministic callee) shares
    // any query token.
    let first = ask(&store, "quantum seed dispatch", ASK_DEFAULT_MIN_CONFIDENCE);
    let second = ask(&store, "quantum seed dispatch", ASK_DEFAULT_MIN_CONFIDENCE);

    let first_names: Vec<&str> = first.items.iter().map(|h| h.symbol_name.as_str()).collect();
    let second_names: Vec<&str> = second
        .items
        .iter()
        .map(|h| h.symbol_name.as_str())
        .collect();
    assert_eq!(
        first_names, second_names,
        "bidirectional PPR ranking must be deterministic across repeated runs"
    );

    assert_eq!(
        first_names.first().copied(),
        Some("quantum_seed_dispatch"),
        "lexical seed must rank first: {first_names:?}"
    );
    assert!(
        first_names.contains(&"orchestrate_pipeline"),
        "deterministic inbound caller must be promoted by bidirectional PPR: {first_names:?}"
    );
    assert!(
        first_names.contains(&"finalize_output"),
        "deterministic outbound callee must be promoted by bidirectional PPR: {first_names:?}"
    );
    assert!(
        !first_names.contains(&"idle_worker"),
        "disconnected symbol must not be promoted: {first_names:?}"
    );
}

#[test]
fn bidirectional_ppr_promotes_deterministic_callers_and_callees_and_excludes_speculative() {
    // `quokka_seed` is the ONLY symbol matching query "quokka".
    // - `inbound_orchestrator` deterministically calls `quokka_seed` (inbound edge).
    // - `quokka_seed` deterministically calls `outbound_worker` (outbound edge).
    // - `quokka_seed` also calls ambiguous `ambig_target` (speculative < 1.0 edge).
    // Neither `inbound_orchestrator` nor `outbound_worker` shares any query term
    // with "quokka", so they can only enter the ranked output via bidirectional
    // deterministic PPR promotion.
    let store = store_of(&[
        (
            "flow.py",
            "def inbound_orchestrator():\n    return quokka_seed()\n\n\
             def quokka_seed():\n    outbound_worker()\n    ambig_target()\n\n\
             def outbound_worker():\n    return 42\n",
        ),
        ("ambig1.py", "def ambig_target():\n    return 1\n"),
        ("ambig2.py", "def ambig_target():\n    return 2\n"),
    ]);

    let resp = ask(&store, "quokka", ASK_DEFAULT_MIN_CONFIDENCE);
    let names: Vec<&str> = resp
        .items
        .iter()
        .map(|hit| hit.symbol_name.as_str())
        .collect();
    assert_eq!(
        names.first().copied(),
        Some("quokka_seed"),
        "direct lexical seed must remain rank 1: {names:?}"
    );
    assert!(
        names.contains(&"inbound_orchestrator"),
        "deterministic inbound caller must be promoted via bidirectional PPR: {names:?}"
    );
    assert!(
        names.contains(&"outbound_worker"),
        "deterministic outbound callee must be promoted via bidirectional PPR: {names:?}"
    );
    assert!(
        !names.contains(&"ambig_target"),
        "speculative sub-1.0 callee must stay excluded at default floor: {names:?}"
    );
}

#[test]
fn ask_evidence_emits_untruncated_ranked_files_while_keeping_snippets_within_budget() {
    let mut files: Vec<(String, String)> = Vec::new();
    for i in 0..12 {
        files.push((
            format!("src/mod_{i:02}.py"),
            format!(
                "def telemetry_dispatch_{i}(payload):\n    # body padding {}\n    return payload\n",
                "x".repeat(120)
            ),
        ));
    }
    files.push((
        "tests/test_telemetry.py".to_string(),
        "def test_telemetry_dispatch():\n    assert True\n".to_string(),
    ));
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, s)| (p.as_str(), s.as_str()))
        .collect();
    let store = store_of(&borrowed);

    let budget = 220;
    let pack = StoreQueryEngine::new(&store)
        .ask_evidence("telemetry dispatch", budget, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();

    assert!(
        pack.tokens_used <= budget,
        "verbatim evidence pack must respect token_budget={budget}, got {}",
        pack.tokens_used
    );
    assert!(
        pack.truncated,
        "tight budget must truncate verbatim snippet files: {pack:#?}"
    );
    assert!(
        pack.files.len() < 12,
        "budgeted verbatim files should be a strict prefix: {}",
        pack.files.len()
    );
    assert!(
        pack.ranked_files.len() >= 12,
        "ranked_files must carry the full un-truncated file ranking (got {}): {:#?}",
        pack.ranked_files.len(),
        pack.ranked_files
    );
    // Implementation files must still precede test files in `ranked_files`.
    assert_eq!(
        pack.ranked_files.last().map(|f| f.file_path.as_str()),
        Some("tests/test_telemetry.py"),
        "test file should follow implementation files in ranked_files: {:#?}",
        pack.ranked_files
    );
    // Every shown verbatim file must appear in the same prefix order in `ranked_files`.
    let shown_paths: Vec<&str> = pack.files.iter().map(|f| f.file_path.as_str()).collect();
    let ranked_prefix: Vec<&str> = pack
        .ranked_files
        .iter()
        .take(shown_paths.len())
        .map(|f| f.file_path.as_str())
        .collect();
    assert_eq!(shown_paths, ranked_prefix);
}

#[test]
fn runtime_hybrid_fusion_surfaces_body_text_honors_scope_and_degrades_when_lexical_missing() {
    use std::fs;
    use std::path::PathBuf;

    let tmp = std::env::temp_dir().join(format!(
        "devmap-hybrid-ask-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("src")).unwrap();
    fs::create_dir_all(tmp.join("config")).unwrap();

    let py_src =
        "def handle_request():\n    msg = \"upstream_gateway_timeout_error\"\n    return msg\n";
    let rs_src = "pub fn compute_freshness() -> u32 {\n    42\n}\n";
    let yaml_src = "clouds:\n  prod:\n    region: us-west-2\n    endpoint: clouds_yaml_sentinel\n";
    fs::write(tmp.join("src/client.py"), py_src).unwrap();
    fs::write(tmp.join("src/freshness.rs"), rs_src).unwrap();
    fs::write(tmp.join("config/clouds.yaml"), yaml_src).unwrap();

    // Build a devmap store with `repo_root` pointing at `tmp` (NO lexical.bin yet).
    let extractions = vec![
        extract_file("src/client.py", py_src),
        extract_file("src/freshness.rs", rs_src),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);
    let store = Store::open_in_memory().unwrap();
    let repo_root_str = tmp.to_string_lossy().into_owned();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(repo_root_str),
                ..GenerationWriteOpts::default()
            },
        )
        .unwrap();

    let engine = StoreQueryEngine::new(&store);

    // 1. Without lexical.bin, `ask` degrades cleanly to standalone symbol ranking
    //    and attaches an explicit honesty caveat.
    let without_lex = engine
        .ask("computeFreshness", 10_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();
    assert!(
        without_lex
            .items
            .iter()
            .any(|h| h.symbol_name == "compute_freshness"),
        "standalone ask must still find compute_freshness: {without_lex:?}"
    );
    let caveat = without_lex.walk_incomplete.as_deref().unwrap_or("");
    assert!(
        caveat.contains("lexical.bin"),
        "missing lexical.bin must attach an honesty caveat: {caveat:?}"
    );

    // 2. Build dc-grep's `lexical.bin` index for `tmp`.
    let index_resp = dc_grep::build_index(&dc_grep::IndexRequest {
        root: PathBuf::from(&tmp),
        ..Default::default()
    })
    .expect("dc_grep::build_index");
    assert!(index_resp.ok, "{index_resp:?}");

    // 3. Body-text error string in function body now surfaces in both `ask`
    //    and `ask --evidence`.
    let body_hit = engine
        .ask(
            "upstream_gateway_timeout_error",
            10_000,
            ASK_DEFAULT_MIN_CONFIDENCE,
        )
        .unwrap();
    assert!(
        body_hit
            .items
            .iter()
            .any(|h| h.file_path == "src/client.py"),
        "hybrid ask must surface body-text error string match: {body_hit:?}"
    );
    let body_ev = engine
        .ask_evidence(
            "upstream_gateway_timeout_error",
            10_000,
            ASK_DEFAULT_MIN_CONFIDENCE,
        )
        .unwrap();
    assert!(
        body_ev.files.iter().any(|f| f.file_path == "src/client.py"),
        "hybrid ask --evidence must surface body-text error string match: {body_ev:?}"
    );

    // 4. Config file (`config/clouds.yaml`) not in devmap.sqlite surfaces via hybrid fusion.
    let config_hit = engine
        .ask("clouds_yaml_sentinel", 10_000, ASK_DEFAULT_MIN_CONFIDENCE)
        .unwrap();
    assert!(
        config_hit
            .items
            .iter()
            .any(|h| h.file_path == "config/clouds.yaml"),
        "hybrid ask must surface config file match: {config_hit:?}"
    );

    // 5. `--language` SymbolScope filter is honored on dc-grep results before fusion.
    let rust_scope = devmap_query::SymbolScope::new(&[], &["rust".to_string()]).unwrap();
    let scoped_out = engine
        .ask_scoped(
            "upstream_gateway_timeout_error",
            10_000,
            ASK_DEFAULT_MIN_CONFIDENCE,
            rust_scope.as_ref(),
        )
        .unwrap();
    assert!(
        scoped_out.items.is_empty(),
        "python body-text hit must be filtered out by --language rust scope: {scoped_out:?}"
    );

    let _ = fs::remove_dir_all(&tmp);
}

/// With no published index `dc_grep` scores a live scan of the tree, which `ask`
/// discards for its "no published index" caveat: the scan must not be paid for.
/// With one, the bounds are `dc_grep`'s own.
#[test]
fn an_unindexed_repository_is_not_scanned_for_an_answer_that_is_discarded() {
    let dir = std::env::temp_dir().join(format!("devmap-lexical-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // Twice as many files without the terms, so the terms carry weight.
    for n in 0..120 {
        let source = if n < 40 {
            "def persist_generation(): pass\n"
        } else {
            "def unrelated(): pass\n"
        };
        std::fs::write(dir.join(format!("f{n}.py")), source).unwrap();
    }
    let lexical = || devmap_query::hybrid::ranked_lexical(&dir, "persist generation").unwrap();
    let unindexed = lexical();

    dc_grep::build_index(&dc_grep::IndexRequest {
        root: dir.clone(),
        ..Default::default()
    })
    .expect("dc_grep::build_index");
    let indexed = lexical();
    let _ = std::fs::remove_dir_all(&dir);

    // The shape `ask` turns into its caveat, without the walk behind it.
    assert!(unindexed.fallback_used && unindexed.files_indexed == 0);
    assert!(
        unindexed.fallback_files_scanned <= 1,
        "scanned {} files",
        unindexed.fallback_files_scanned
    );
    assert_eq!(indexed.files_indexed, 120);
    assert_eq!(indexed.files.len(), 40);
}
