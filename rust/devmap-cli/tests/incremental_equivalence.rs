use crate::attack_dsr_quarantine_ownership::v45_shape;

use std::process::Command;

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn build(root: &std::path::Path) {
    let out = Command::new(devmap())
        .args(["build", "."])
        .current_dir(root)
        .output()
        .expect("devmap build");
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Every edge in the committed generation, as a comparable set.
fn graph(root: &std::path::Path) -> Vec<String> {
    let store = devmap_store::Store::open(db_path(root)).unwrap();
    let mut rows = store.latest_edges_for_test().unwrap();
    rows.sort();
    rows
}

/// The committed generation's analysis, as a comparable string.
///
/// Serialized rather than compared field by field so that a field added later
/// is covered without anyone remembering to add it here — the failure this
/// whole test guards against is a part of the generation nobody thought to
/// compare.
fn analysis(root: &std::path::Path) -> String {
    let store = devmap_store::Store::open(db_path(root)).unwrap();
    let summary = store
        .latest_analysis()
        .unwrap()
        .expect("a committed generation carries its analysis");
    serde_json::to_string_pretty(&summary).unwrap()
}

/// The dead-code rows `devmap dead` answers from.
///
/// A separate table from the analysis JSON above, and the one a consumer
/// actually reads, so it is compared separately rather than assumed to agree.
fn dead(root: &std::path::Path) -> Vec<String> {
    let store = devmap_store::Store::open(db_path(root)).unwrap();
    let mut rows: Vec<String> = store
        .latest_dead_symbols()
        .unwrap()
        .into_iter()
        .map(|report| {
            format!(
                "{}::{} {:.3} exempt={} {:?}",
                report.file_path,
                report.symbol_name,
                report.confidence,
                report.is_exempt,
                report.exemption_reason
            )
        })
        .collect();
    rows.sort();
    rows
}

/// An incremental build must produce the same graph as a cold build.
///
/// B3/SC2 resolves only the files a change can reach: the changed files plus
/// every file mentioning a name whose definition moved. That is sound because
/// the resolver's two global indexes are keyed by symbol name — but "sound
/// because of an argument" is exactly what SC16 was, where an incremental build
/// diverged permanently and no gate could see it. So the property is asserted
/// directly: edit a file, build incrementally, then build the identical tree
/// cold, and require the graphs to be equal.
#[test]
fn an_incremental_build_equals_a_cold_build() {
    let root = crate::testdir::create("incr");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.py"), "def a():\n    return helper()\n").unwrap();
    std::fs::write(src.join("b.py"), "def helper():\n    return 1\n").unwrap();
    std::fs::write(
        src.join("c.py"),
        "from b import helper\n\ndef c():\n    return helper()\n",
    )
    .unwrap();

    build(&root);

    // Change a definition other files depend on: `helper` gains a sibling, so
    // the symbol index changes for a name two other files call.
    std::fs::write(
        src.join("b.py"),
        "def helper():\n    return 1\n\ndef helper_two():\n    return 2\n",
    )
    .unwrap();
    build(&root);
    let incremental = graph(&root);

    // Same tree, no history.
    std::fs::remove_dir_all(devmap_extract::paths::state_dir(&root)).unwrap();
    build(&root);
    let cold = graph(&root);

    assert_eq!(
        incremental, cold,
        "an incremental build must produce exactly the cold graph"
    );
    assert!(
        !cold.is_empty(),
        "fixture precondition: the graph is non-empty"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// The same property as above, over the part of the generation that is *not*
/// the graph, on a tree where the affected set is genuinely a small subset.
///
/// The test above passes a three-file fixture where editing one file makes the
/// other two affected too, so the incremental path barely narrows anything —
/// and it compares only the edges, which carry forward correctly by
/// construction. Both of those were why it stayed green through a defect that
/// committed 433 dead-code candidates where a cold build found 14: the analyser
/// was handed the changed file's edges alone, and liveness and clustering are
/// global questions that no subset of the edges can answer.
///
/// So this fixture is twenty independent modules, of which an edit touches one,
/// and the assertion is the whole generation: edges, the analysis summary, and
/// the dead-code rows a consumer reads.
#[test]
fn an_incremental_build_equals_a_cold_build_in_analysis_too() {
    let root = crate::testdir::create("incr-analysis");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Twenty modules that do not mention each other, so editing one leaves the
    // other nineteen unaffected — which is the case the subset path narrows to
    // and the case the old fixture could not produce.
    for index in 0..20 {
        std::fs::write(
            src.join(format!("mod_{index}.py")),
            format!(
                "def leaf_{index}():\n    return {index}\n\n\ndef caller_{index}():\n    return leaf_{index}()\n"
            ),
        )
        .unwrap();
    }
    // One hub that calls across files, so the graph is not twenty islands.
    std::fs::write(
        src.join("hub.py"),
        "from mod_0 import caller_0\nfrom mod_1 import caller_1\n\n\ndef hub():\n    return caller_0() + caller_1()\n",
    )
    .unwrap();

    build(&root);
    let cold_first = analysis(&root);
    assert!(
        cold_first.contains("\"total_edges\""),
        "fixture precondition: an analysis was committed"
    );

    // Edit one leaf. Nothing else names `leaf_19`, so the affected set is this
    // file alone and the subset path narrows as far as it ever does.
    std::fs::write(
        src.join("mod_19.py"),
        "def leaf_19():\n    return 19\n\n\ndef caller_19():\n    return leaf_19() + 1\n",
    )
    .unwrap();
    build(&root);

    let incremental_graph = graph(&root);
    let incremental_analysis = analysis(&root);
    let incremental_dead = dead(&root);

    // Same tree, no history.
    std::fs::remove_dir_all(devmap_extract::paths::state_dir(&root)).unwrap();
    build(&root);

    assert_eq!(
        incremental_graph,
        graph(&root),
        "an incremental build must store exactly the cold graph"
    );
    assert_eq!(
        incremental_dead,
        dead(&root),
        "an incremental build must store exactly the cold dead-code rows; \
         a symbol reported callerless here is one somebody deletes"
    );
    assert_eq!(
        incremental_analysis,
        analysis(&root),
        "an incremental build must store exactly the cold analysis"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// A fixture of independent modules plus one hub, so an edit to a single leaf
/// leaves the rest unaffected and the differential path narrows as far as it
/// ever does.
fn write_fixture(src: &std::path::Path, modules: usize) {
    std::fs::create_dir_all(src).unwrap();
    for index in 0..modules {
        std::fs::write(
            src.join(format!("mod_{index}.py")),
            format!(
                "def leaf_{index}():\n    return {index}\n\n\ndef caller_{index}():\n    return leaf_{index}()\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        src.join("hub.py"),
        "from mod_0 import caller_0\nfrom mod_1 import caller_1\n\n\ndef hub():\n    return caller_0() + caller_1()\n",
    )
    .unwrap();
}

/// The store the build under test writes.
///
/// Resolved rather than spelled out, so these tests follow
/// `devmap_extract::paths` wherever the state directory goes. They are about
/// incremental-vs-cold equivalence; which directory holds the store is not
/// their claim to make, and a literal here would fail the day the layout
/// changes for reasons that have nothing to do with what they assert.
fn db_path(root: &std::path::Path) -> std::path::PathBuf {
    devmap_extract::paths::store_path(root)
}

/// Rewrite the stored payload identity of the latest generation, which is what
/// upgrading the kernel does to a store that already has one: same bytes on
/// disk, same content hashes, rows produced by an extractor that no longer
/// exists.
fn age_stored_payloads(root: &std::path::Path, analyzer: Option<&str>) {
    let conn = rusqlite::Connection::open(db_path(root)).unwrap();
    // `generation_files` is a view since schema v17 and is not updatable; the
    // identity lives on `file_payloads`, and it is unique per
    // (file, content, language, grammar, analyzer).
    //
    // That uniqueness is why this is three statements rather than one. Aging a
    // payload *changes its identity*, and a store that has been aged before can
    // already hold the aged twin — so a blind update collides. What the fixture
    // means is "every stored payload now looks like an older kernel wrote it",
    // and the honest way to say that is: age what can be aged, repoint anything
    // whose aged twin already exists, then drop what nothing points at.
    let changed = age_payloads(&conn, analyzer);
    assert!(
        changed > 0,
        "fixture precondition: a generation exists to age"
    );
}

/// Re-stamp every stored payload with `analyzer`, merging duplicates.
fn age_payloads(conn: &rusqlite::Connection, analyzer: Option<&str>) -> usize {
    // The twin of a payload: same file and content, differing only in the
    // analyzer identity, already carrying the value we are aging towards.
    const TWIN: &str = "SELECT o.payload_id FROM file_payloads o
                         WHERE o.file_id = mine.file_id
                           AND o.content_hash = mine.content_hash
                           AND o.language = mine.language
                           AND COALESCE(o.grammar_version, '') = COALESCE(mine.grammar_version, '')
                           AND COALESCE(o.analyzer_version, '') = COALESCE(?1, '')
                           AND o.payload_id <> mine.payload_id";

    let aged = conn
        .execute(
            &format!(
                "UPDATE file_payloads AS mine SET analyzer_version = ?1
                  WHERE COALESCE(mine.analyzer_version, '') <> COALESCE(?1, '')
                    AND NOT EXISTS ({TWIN})"
            ),
            rusqlite::params![analyzer],
        )
        .unwrap();

    let repointed = conn
        .execute(
            &format!(
                "UPDATE file_rows SET payload_id = (
                     SELECT ({TWIN}) FROM file_payloads mine
                      WHERE mine.payload_id = file_rows.payload_id)
                  WHERE EXISTS (
                     SELECT 1 FROM file_payloads mine
                      WHERE mine.payload_id = file_rows.payload_id
                        AND COALESCE(mine.analyzer_version, '') <> COALESCE(?1, '')
                        AND EXISTS ({TWIN}))"
            ),
            rusqlite::params![analyzer],
        )
        .unwrap();

    // What nothing points at goes, with the rows derived from it: since v28 a
    // payload owns its symbols, literals and full-text entries — every index
    // keyed by the same rowid: `nodes_fts`, the BM25 `ask_fts` (v32) and the
    // body-token `ask_body_fts` (v45).
    // Leaving an `ask_fts` row behind for a retired payload is a state the
    // store's own retention never produces, and the next payload to reuse
    // that id would collide with it.
    const ORPHAN: &str = "payload_id NOT IN (SELECT payload_id FROM file_rows)";
    for fts in ["nodes_fts", "ask_fts", "ask_body_fts"] {
        conn.execute(
            &format!("DELETE FROM {fts} WHERE (rowid >> 24) IN (SELECT payload_id FROM file_payloads WHERE {ORPHAN})"),
            [],
        )
        .unwrap();
    }
    for table in [
        "payload_nodes",
        "literal_rows",
        "clone_block_rows",
        "file_payloads",
    ] {
        conn.execute(&format!("DELETE FROM {table} WHERE {ORPHAN}"), [])
            .unwrap();
    }

    aged + repointed
}

/// Copy a working tree without its index, so the same sources can be built cold.
fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        // Both state directory names: the source tree may carry either, and a
        // copy that brought one along would not be a cold build.
        if devmap_extract::paths::is_state_dir_name(&name.to_string_lossy()) {
            continue;
        }
        let target = to.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// The whole committed generation, as one comparable value.
fn generation(root: &std::path::Path) -> (Vec<String>, String, Vec<String>) {
    (graph(root), analysis(root), dead(root))
}

/// Building the same sources with no history, for comparison.
fn cold_generation(
    tree: &std::path::Path,
    scratch: &std::path::Path,
) -> (Vec<String>, String, Vec<String>) {
    let _ = std::fs::remove_dir_all(scratch);
    copy_tree(tree, scratch);
    build(scratch);
    generation(scratch)
}

/// Delete stored edges from the latest generation, which is what a *less
/// capable* extractor leaves behind.
///
/// Relabelling a version string is not enough to reproduce this: the rows would
/// still be the ones today's extractor produces, so nothing would disagree. The
/// real store held rows written when eleven languages had no call extraction at
/// all, so the previous generation genuinely carried fewer edges for files
/// whose bytes never changed. Removing rows reproduces that, and only that.
fn drop_stored_edges(root: &std::path::Path, keep_source: &str, drop_count: usize) {
    let conn = rusqlite::Connection::open(db_path(root)).unwrap();
    let removed = conn
        .execute(
            // `generation_edges` is a view over the validity ranges since v18
            // and is not deletable; the rows live in `edge_rows`, keyed by
            // `edge_id`. Only currently-valid rows are removed — a closed row
            // is already invisible to the latest generation, so deleting one
            // would not reproduce anything.
            "DELETE FROM edge_facts
             WHERE valid_to IS NULL
               AND edge_id IN (
                 SELECT e.edge_id FROM edge_rows e
                 JOIN paths sp ON sp.id = e.source_file_id
                 WHERE e.valid_to IS NULL
                   AND sp.path <> ?1
                 LIMIT ?2
             )",
            rusqlite::params![keep_source, drop_count as i64],
        )
        .unwrap();
    assert_eq!(
        removed, drop_count,
        "fixture precondition: the generation had edges to remove"
    );
}

/// Upgrading the kernel must cost one full build, not the store.
///
/// The extraction cache keys on `(content hash, grammar version, analyzer
/// version)` and correctly re-extracts after a bump. The *generation* carried
/// its rows forward on the content hash alone, so an upgraded kernel kept
/// committing generations assembled from payloads the previous kernel wrote.
/// Nothing noticed until a file changed, at which point the stored edges and
/// the fresh analysis disagreed and the write was refused — measured on
/// DevCouncil at 65,615 stored against 65,798 analysed, with `dev map`
/// unusable until the database was deleted by hand.
///
/// Both endings are asserted: the build succeeds, *and* what it stored is the
/// cold answer rather than a mix of two kernels.
#[test]
fn a_generation_from_an_older_extractor_is_rebuilt_not_refused() {
    let root = crate::testdir::create("aged");
    write_fixture(&root.join("src"), 20);
    build(&root);

    // An older kernel: fewer edges recorded, and a payload identity that says
    // so. The edited file's own edges are left alone so the divergence lives
    // entirely in files the differential path would carry forward.
    drop_stored_edges(&root, "src/mod_19.py", 3);
    age_stored_payloads(&root, Some("0.0.9:extract-v1"));

    std::fs::write(
        root.join("src/mod_19.py"),
        "def leaf_19():\n    return 19\n\n\ndef caller_19():\n    return leaf_19() + 1\n",
    )
    .unwrap();
    build(&root);

    let scratch = crate::testdir::create("aged-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &scratch),
        "a build over an aged store must store the cold answer, not a mix of two kernels"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The same recovery when the payload identity gives no warning at all.
///
/// The identity gate catches an upgraded extractor. It cannot catch an edge
/// that resolves differently today for a file whose own bytes never changed —
/// a Go package renamed, an import alias repointed, a name that became
/// ambiguous — because the affected-set closure keys on symbol names and those
/// did not move. That case reached the same refusal, and no version check
/// would have prevented it.
///
/// So the fixture leaves the identity current and only makes the stored edges
/// disagree with what a fresh resolution produces. The build must still commit
/// the cold answer, because edges now come from this build's resolution rather
/// than from the generation before it.
#[test]
fn stored_edges_that_disagree_with_a_fresh_resolution_are_replaced_not_carried() {
    let root = crate::testdir::create("drift");
    write_fixture(&root.join("src"), 20);
    build(&root);

    drop_stored_edges(&root, "src/mod_4.py", 5);

    std::fs::write(
        root.join("src/mod_4.py"),
        "def leaf_4():\n    return 4\n\n\ndef caller_4():\n    return leaf_4() + 4\n",
    )
    .unwrap();
    build(&root);

    let scratch = crate::testdir::create("drift-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &scratch),
        "stored edges must be this build's resolution, whatever the previous generation held"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// A dead row can cite a call in another file. Moving that call inside a body
/// changes no edge, no unresolved reference and no declaration, only the byte
/// the row of the file nobody edited cites.
///
/// The broken script makes the status `Partial`, as a real repository's is. The
/// scoped analysis carries that, so the store is what has to see the moved byte.
#[test]
fn a_dead_row_citing_a_call_that_moved_in_another_file_is_not_carried() {
    let root = scratch("moved-dead-evidence");
    let cold_root = scratch("moved-dead-evidence-cold");
    write_independent_tree(&root);
    let caller = |body: &str| format!("def run(thing):\n    {body}\n    return 0\n");
    for (path, text) in [
        (
            "src/broken.py",
            "def ok():\n    return 1\n\n\n?? !! ))) (((\n\n\ndef after():\n    return ok()\n",
        ),
        ("src/owner.py", "def settle():\n    return 1\n"),
    ] {
        std::fs::write(root.join(path), text).unwrap();
    }
    std::fs::write(root.join("src/user.py"), caller("pass; thing.settle()")).unwrap();
    build(&root);

    let rows = |root: &std::path::Path| {
        devmap_store::Store::open(db_path(root))
            .unwrap()
            .latest_dead_symbols()
            .unwrap()
    };
    let cited = |root: &std::path::Path| {
        let evidence = rows(root)
            .into_iter()
            .find(|row| row.file_path == "src/owner.py" && row.symbol_name == "settle")
            .expect("a function no edge reaches has a dead row")
            .evidence
            .expect("a row something may reach cites the site");
        assert_eq!(evidence.first_path.as_deref(), Some("src/user.py"));
        evidence.first_byte.expect("the cited site has a byte")
    };
    let before = cited(&root);

    let swapped = caller("thing.settle(); pass");
    for (what, source, carried) in [
        ("the call moves", swapped.clone(), false),
        (
            "nothing the rows read moves",
            format!("{swapped}\n# a note\n"),
            true,
        ),
    ] {
        std::fs::write(root.join("src/user.py"), source).unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(true),
            "{what}: {out}"
        );
        let _ = cold_generation(&root, &cold_root);
        assert_eq!(
            cited(&cold_root) + 6,
            before,
            "{what}: `pass; ` was 6 bytes"
        );
        // Every stored field, evidence included; `dead` leaves it out.
        assert_eq!(
            format!("{:#?}", rows(&root)),
            format!("{:#?}", rows(&cold_root)),
            "{what}"
        );
        assert_eq!(
            out["persist_fast_path"]["dead_symbols_carried"].as_bool(),
            Some(carried),
            "{what}: {out}"
        );
    }

    let _ = std::fs::remove_dir_all(&cold_root);
    let _ = std::fs::remove_dir_all(&root);
}

/// A delta build holds only part of the corpus, and its report is of all of it.
///
/// Two trees. The first holds files that failed to parse, which the report lists
/// whether or not this build read them. The second holds none, and its
/// `unresolved_*` tallies are counted from the store.
#[test]
fn a_delta_build_reports_the_whole_tree() {
    let failed_paths = |out: &serde_json::Value| -> Vec<String> {
        out["parse_failed_files"]
            .as_array()
            .unwrap_or_else(|| panic!("no parse_failed_files list: {out}"))
            .iter()
            .map(|row| row["path"].as_str().unwrap().to_string())
            .collect()
    };
    let note_last_module = |root: &std::path::Path, body: &str| {
        std::fs::write(
            root.join("src/mod_19.py"),
            format!("def leaf_19():\n    return 19\n\n\ndef caller_19():\n    return {body}\n"),
        )
        .unwrap();
    };

    // No linked grammar reads `.vb`, so it is a failed parse, not a partial one,
    // and one that leaves the analysis `Ok`: no Python file can be called from it.
    let root = scratch("delta-report-failed");
    let cold_root = scratch("delta-report-failed-cold");
    write_independent_tree(&root);
    let write = |path: &str, text: &str| std::fs::write(root.join(path), text).unwrap();
    let notebook = "{\"cells\": [], \"metadata\": {\"language_info\": {\"name\": \"python\"}}, \"nbformat\": 4, \"nbformat_minor\": 5}\n";
    write("src/broken.vb", "kept()\n");
    write("src/note.ipynb", notebook);
    let first = build_json(&root);
    assert_eq!(failed_paths(&first), ["src/broken.vb"], "{first}");

    // Each edit, the failures it leaves, and whether a delta build takes it.
    // A delta build refuses a deleted file (`deleted_paths` in the CLI build), a
    // new file, and a changed file in a language it cannot index again, such as
    // a notebook (`update_extractions_delta`). So today a delta build only
    // carries a failure it did not read; the other edits hold the full builds
    // that add or drop one.
    type Edit<'a> = (&'a str, Box<dyn Fn() + 'a>, &'a [&'a str], bool);
    let both: &[&str] = &["src/broken.vb", "src/note.ipynb"];
    let edits: [Edit; 11] = [
        (
            "an unrelated edit",
            Box::new(|| note_last_module(&root, "leaf_19()  # a note")),
            &["src/broken.vb"],
            true,
        ),
        (
            "an edit that changes a fact",
            Box::new(|| note_last_module(&root, "leaf_19() + len([])")),
            &["src/broken.vb"],
            true,
        ),
        (
            "an edit that breaks a file",
            Box::new(|| write("src/note.ipynb", "{")),
            both,
            false,
        ),
        (
            "an unrelated edit beside two broken files",
            Box::new(|| note_last_module(&root, "leaf_19()  # two")),
            both,
            true,
        ),
        (
            "a broken file fixed",
            Box::new(|| write("src/note.ipynb", notebook)),
            &["src/broken.vb"],
            false,
        ),
        (
            "a broken file edited",
            Box::new(|| write("src/broken.vb", "kept(1)\n")),
            &["src/broken.vb"],
            false,
        ),
        (
            "a second broken file added",
            Box::new(|| write("src/second.vb", "other()\n")),
            &["src/broken.vb", "src/second.vb"],
            false,
        ),
        (
            "a broken file renamed",
            Box::new(|| {
                std::fs::rename(root.join("src/second.vb"), root.join("src/third.vb")).unwrap()
            }),
            &["src/broken.vb", "src/third.vb"],
            false,
        ),
        (
            "a broken file deleted",
            Box::new(|| std::fs::remove_file(root.join("src/broken.vb")).unwrap()),
            &["src/third.vb"],
            false,
        ),
        (
            "a broken file now ignored",
            Box::new(|| write(".ignore", "src/third.vb\n")),
            &[],
            false,
        ),
        (
            "an unrelated edit of a tree with none left",
            Box::new(|| note_last_module(&root, "leaf_19()")),
            &[],
            true,
        ),
    ];
    for (what, edit, expected, by_delta) in edits {
        edit();
        let out = build_json(&root);
        let _ = std::fs::remove_dir_all(&cold_root);
        copy_tree(&root, &cold_root);
        let cold = build_json(&cold_root);
        assert_eq!(failed_paths(&cold), expected, "{what}: {cold}");
        assert_eq!(
            out["parse_failed_files"], cold["parse_failed_files"],
            "{what}: {out}"
        );
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(by_delta),
            "{what}: {out}"
        );
        // Both routes of a delta build: over the slice, and over the graph
        // reassembled from the store.
        let scoped = match what {
            "an unrelated edit" => Some(true),
            "an edit that changes a fact" => Some(false),
            _ => None,
        };
        if let Some(scoped) = scoped {
            assert_eq!(
                out["persist_fast_path"]["scoped_stage2_stage3"].as_bool(),
                Some(scoped),
                "{what}: {out}"
            );
        }
    }
    let _ = std::fs::remove_dir_all(&cold_root);

    // The text summary counts from the same list.
    write("src/broken.vb", "kept()\n");
    build(&root);
    note_last_module(&root, "leaf_19()  # again");
    let text = Command::new(devmap())
        .args(["build", "."])
        .current_dir(&root)
        .output()
        .expect("devmap build");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&text.stdout),
        String::from_utf8_lossy(&text.stderr)
    );
    assert!(text.contains("Parse failed: 1 file(s)"), "{text}");
    let _ = std::fs::remove_dir_all(&root);

    let root = scratch("delta-report-tallies");
    write_independent_tree(&root);
    std::fs::write(
        root.join("src/open.py"),
        "import os\n\n\ndef run(thing, callback):\n    print(len(thing))\n    os.getcwd()\n    thing.method()\n    callback()\n    nowhere()\n",
    )
    .unwrap();
    build(&root);
    note_last_module(&root, "leaf_19()  # a note");
    let delta = build_json(&root);
    assert_eq!(delta["delta_index_used"].as_bool(), Some(true), "{delta}");
    assert_eq!(
        delta["persist_fast_path"]["scoped_stage2_stage3"].as_bool(),
        Some(true),
        "the tallies must be those of a build that did not reassemble the graph: {delta}"
    );
    let full = Command::new(devmap())
        .args(["--json", "build", ".", "--full"])
        .current_dir(&root)
        .output()
        .expect("devmap --json build --full");
    assert!(
        full.status.success(),
        "build --full failed: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    let full: serde_json::Value = serde_json::from_slice(&full.stdout).unwrap();
    assert_eq!(full["delta_index_used"].as_bool(), Some(false), "{full}");
    let tallies = |out: &serde_json::Value| -> Vec<(String, u64)> {
        out.as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with("unresolved_"))
            .map(|(key, count)| (key.clone(), count.as_u64().unwrap()))
            .collect()
    };
    assert!(
        tallies(&full)
            .iter()
            .filter(|(_, count)| *count > 0)
            .count()
            >= 4,
        "fixture precondition: several tallies to compare: {full}"
    );
    assert_eq!(tallies(&delta), tallies(&full));
    let _ = std::fs::remove_dir_all(&root);
}

/// Two calls swap receivers and every unresolved name stays. `ext` is an import,
/// so `ext.gone()` is known to mean something else; `thing` is anything, so
/// `thing.gone()` may be the `gone` nothing else calls, which is then no longer
/// confidently dead. The file declaring it is not edited and no edge reaches it.
#[test]
fn a_dead_verdict_follows_the_receiver_of_an_unbound_call_elsewhere() {
    let root = scratch("dead-verdict-receiver");
    let cold_root = scratch("dead-verdict-receiver-cold");
    write_independent_tree(&root);
    std::fs::create_dir_all(root.join("web")).unwrap();
    let app = |first: &str, second: &str| {
        format!(
            "import * as ext from 'ext';\n\nexport function run(thing) {{\n  {first}.other();\n  {second}.gone();\n}}\n"
        )
    };
    std::fs::write(
        root.join("web/lib.ts"),
        "export const kept = 1;\n\nfunction gone() {\n  return kept;\n}\n",
    )
    .unwrap();
    std::fs::write(root.join("web/app.ts"), app("thing", "ext")).unwrap();
    build(&root);

    let verdict = |rows: &[String]| {
        rows.iter()
            .find(|row| row.starts_with("web/lib.ts::gone "))
            .unwrap_or_else(|| panic!("no dead row for gone: {rows:?}"))
            .clone()
    };
    let confident = verdict(&dead(&root));
    assert!(confident.contains(" 0.900 "), "{confident}");

    for (what, first, second, still) in [
        ("a call that may be it appears", "ext", "thing", false),
        ("and goes away again", "thing", "ext", true),
    ] {
        std::fs::write(root.join("web/app.ts"), app(first, second)).unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(true),
            "{what}: {out}"
        );
        let cold = cold_generation(&root, &cold_root).2;
        assert_eq!(verdict(&cold) == confident, still, "{what}: {cold:?}");
        assert_eq!(dead(&root), cold, "{what}");
    }

    let _ = std::fs::remove_dir_all(&cold_root);
    let _ = std::fs::remove_dir_all(&root);
}

/// What decides a dead verdict can sit in a file other than the one declaring
/// the symbol, and move with no edge, no unresolved reference and no declaration.
///
/// `Run: runAlpha` names a function two platform files declare. The resolver
/// abstains between them, so the mention is no edge, and liveness spares both
/// declarations for being named. Naming `runBravo` instead flips four verdicts
/// in files the build did not extract.
#[test]
fn a_dead_verdict_another_file_decides_is_not_carried() {
    let root = scratch("dead-verdict-elsewhere");
    let cold_root = scratch("dead-verdict-elsewhere-cold");
    write_independent_tree(&root);
    std::fs::create_dir_all(root.join("mapcli")).unwrap();
    let handlers = |os: &str| {
        format!(
            "//go:build {os}\n\npackage mapcli\n\nfunc runAlpha() {{}}\n\nfunc runBravo() {{}}\n"
        )
    };
    let registry = |handler: &str| {
        format!("package mapcli\n\nfunc Commands() []*Command {{\n\treturn []*Command{{{{Run: {handler}}}}}\n}}\n")
    };
    for (path, text) in [
        ("go.mod", "module example.com/tool\n\ngo 1.21\n".to_string()),
        (
            "mapcli/command.go",
            "package mapcli\n\ntype Command struct {\n\tRun func()\n}\n".to_string(),
        ),
        ("mapcli/run_linux.go", handlers("linux")),
        ("mapcli/run_windows.go", handlers("windows")),
        ("mapcli/registry.go", registry("runAlpha")),
    ] {
        std::fs::write(root.join(path), text).unwrap();
    }
    build(&root);

    let exempt = |rows: &[String], symbol: &str| -> Vec<bool> {
        ["linux", "windows"]
            .iter()
            .map(|os| {
                let row = format!("mapcli/run_{os}.go::{symbol} ");
                rows.iter()
                    .find(|have| have.starts_with(&row))
                    .unwrap_or_else(|| panic!("no dead row for {row}: {rows:?}"))
                    .contains("exempt=true")
            })
            .collect()
    };
    let before = dead(&root);
    assert_eq!(exempt(&before, "runAlpha"), [true, true], "{before:?}");
    assert_eq!(exempt(&before, "runBravo"), [false, false], "{before:?}");

    for (what, source, carried) in [
        ("another function is named", registry("runBravo"), false),
        (
            "nothing a verdict reads moves",
            format!("{}\n// a note\n", registry("runBravo")),
            true,
        ),
    ] {
        std::fs::write(root.join("mapcli/registry.go"), source).unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(true),
            "{what}: {out}"
        );
        let rows = dead(&root);
        assert_eq!(
            exempt(&rows, "runAlpha"),
            [false, false],
            "{what}: {rows:?}"
        );
        assert_eq!(exempt(&rows, "runBravo"), [true, true], "{what}: {rows:?}");
        assert_eq!(rows, cold_generation(&root, &cold_root).2, "{what}");
        assert_eq!(
            out["persist_fast_path"]["dead_symbols_carried"].as_bool(),
            Some(carried),
            "{what}: {out}"
        );
    }

    let _ = std::fs::remove_dir_all(&cold_root);
    let _ = std::fs::remove_dir_all(&root);
}

/// A row from before the identity columns existed carries no identity, and
/// unknown is not a match. Fail closed: rebuild rather than reuse.
#[test]
fn a_generation_with_no_recorded_identity_is_rebuilt_not_reused() {
    let root = crate::testdir::create("nullid");
    write_fixture(&root.join("src"), 20);
    build(&root);

    drop_stored_edges(&root, "src/mod_7.py", 3);
    age_stored_payloads(&root, None);

    std::fs::write(
        root.join("src/mod_7.py"),
        "def leaf_7():\n    return 7\n\n\ndef caller_7():\n    return leaf_7() + 7\n",
    )
    .unwrap();
    build(&root);

    let scratch = crate::testdir::create("nullid-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &scratch),
        "a generation with no recorded payload identity must not be carried forward"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Deterministic pseudo-random source. A fixed seed keeps a failure
/// reproducible; `Math.random`-style churn that cannot be replayed is not
/// evidence of anything.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn pick(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound.max(1)
    }
}

/// The property, under churn the fixed fixtures do not produce.
///
/// Every targeted test above encodes a failure somebody already found. This one
/// exists for the ones nobody has: a few hundred builds of edits, renames,
/// additions, deletions, simulated kernel upgrades and simulated
/// less-capable-extractor generations, in orders no one chose, each followed by
/// the same question — is the committed generation the one a cold build of these
/// exact bytes produces?
///
/// It is the assertion that does not depend on knowing *why* the differential
/// path might diverge, which is the part that kept being wrong.
#[test]
fn an_incremental_build_equals_a_cold_build_under_random_churn() {
    let root = crate::testdir::create("churn");
    let scratch = crate::testdir::create("churn-cold");
    let _ = std::fs::remove_dir_all(&root);
    let src = root.join("src");
    write_fixture(&src, 12);
    build(&root);

    // Seed and length are overridable so the same test can be swept across many
    // seeds without editing it; the defaults keep the checked-in run fixed and
    // reproducible.
    let seed = std::env::var("DEVMAP_CHURN_SEED")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(0x5EED_1234_ABCD_0001);
    let rounds = std::env::var("DEVMAP_CHURN_ROUNDS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(40);
    let mut rng = Lcg(seed);
    let mut live: Vec<usize> = (0..12).collect();
    let mut next_module = 12usize;

    for round in 0..rounds {
        // Every write carries `# rev {round}` so the bytes always move. Without
        // it an "edit" could reproduce the file's current contents — seed 3
        // round 1 wrote the value that was already there — and the build would
        // correctly do nothing, leaving the round asserting against a store the
        // build was never asked to touch.
        let operation = rng.pick(6);
        let description = match operation {
            // Edit a body: same symbols, different calls.
            0 => {
                let index = live[rng.pick(live.len())];
                let extra = rng.pick(5);
                std::fs::write(
                    src.join(format!("mod_{index}.py")),
                    format!(
                        "# rev {round}\ndef leaf_{index}():\n    return {extra}\n\n\ndef caller_{index}():\n    return leaf_{index}() + {extra}\n"
                    ),
                )
                .unwrap();
                format!("edit mod_{index}")
            }
            // Rename a definition, which moves a name other files may call.
            1 => {
                let index = live[rng.pick(live.len())];
                std::fs::write(
                    src.join(format!("mod_{index}.py")),
                    format!(
                        "def leaf_{index}_v{round}():\n    return {index}\n\n\ndef caller_{index}():\n    return leaf_{index}_v{round}()\n"
                    ),
                )
                .unwrap();
                format!("rename in mod_{index}")
            }
            // Add a module that calls into an existing one.
            2 => {
                let target = live[rng.pick(live.len())];
                let index = next_module;
                next_module += 1;
                std::fs::write(
                    src.join(format!("mod_{index}.py")),
                    format!(
                        "from mod_{target} import caller_{target}\n\n\ndef leaf_{index}():\n    return caller_{target}()\n"
                    ),
                )
                .unwrap();
                live.push(index);
                format!("add mod_{index}")
            }
            // Remove a module other files may still import.
            3 if live.len() > 4 => {
                let slot = rng.pick(live.len());
                let index = live.remove(slot);
                std::fs::remove_file(src.join(format!("mod_{index}.py"))).unwrap();
                format!("delete mod_{index}")
            }
            // The kernel was upgraded under a store that already had rows.
            4 => {
                age_stored_payloads(&root, Some("0.0.9:extract-v1"));
                let index = live[rng.pick(live.len())];
                std::fs::write(
                    src.join(format!("mod_{index}.py")),
                    format!(
                        "# rev {round}\ndef leaf_{index}():\n    return {round}\n\n\ndef caller_{index}():\n    return leaf_{index}()\n"
                    ),
                )
                .unwrap();
                format!("aged payloads, then edit mod_{index}")
            }
            // The previous generation recorded fewer edges than this extractor
            // finds — an older kernel's answer, with a current-looking identity.
            _ => {
                let index = live[rng.pick(live.len())];
                let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
                conn.execute(
                    "DELETE FROM edge_facts
                      WHERE valid_to IS NULL
                        AND edge_id IN (
                          SELECT edge_id FROM edge_rows WHERE valid_to IS NULL LIMIT 2
                        )",
                    [],
                )
                .unwrap();
                std::fs::write(
                    src.join(format!("mod_{index}.py")),
                    format!(
                        "# rev {round}\ndef leaf_{index}():\n    return {round}0\n\n\ndef caller_{index}():\n    return leaf_{index}()\n"
                    ),
                )
                .unwrap();
                format!("dropped stored edges, then edit mod_{index}")
            }
        };

        build(&root);
        assert_eq!(
            generation(&root),
            cold_generation(&root, &scratch),
            "seed {seed} round {round} ({description}): the incremental generation diverged from a cold build"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// `--affected` skips the closure that decides a cold build is needed, so it
/// reaches the differential write with an aged store behind it.
///
/// That path stays correct for a reason worth pinning: the CLI holds the whole
/// tree in memory, so a file whose stored payload fails the identity gate is
/// simply written fresh instead of carried. Nothing is refused and nothing
/// stale survives. The daemon, which passes only the files it re-extracted, is
/// the caller that cannot do this — and it checks the identity before it
/// builds.
#[test]
fn an_explicit_affected_list_over_an_aged_store_still_equals_a_cold_build() {
    let root = crate::testdir::create("explicit");
    write_fixture(&root.join("src"), 20);
    build(&root);

    drop_stored_edges(&root, "src/mod_11.py", 4);
    age_stored_payloads(&root, Some("0.0.9:extract-v1"));

    std::fs::write(
        root.join("src/mod_11.py"),
        "def leaf_11():\n    return 11\n\n\ndef caller_11():\n    return leaf_11() + 11\n",
    )
    .unwrap();

    let out = std::process::Command::new(devmap())
        .args(["build", ".", "--affected", "src/mod_11.py"])
        .current_dir(&root)
        .output()
        .expect("devmap build --affected");
    assert!(
        out.status.success(),
        "an explicit affected list must not be refused: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let scratch = crate::testdir::create("explicit-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &scratch),
        "a differential write driven by --affected must still store the cold answer"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The no-change fast path must ask *which kernel* wrote what it is about to
/// call current.
///
/// Skipping resolve and analyse when the tree is byte-for-byte the committed
/// one saves more than half a build, and it is right — for one kernel. Across
/// an upgrade the same bytes produce a different graph, which is what an
/// extraction schema bump is, so content hashes alone reported a generation as
/// current that this kernel would never have written. Measured on DevCouncil:
/// the first `dev map` after two bumps printed "No source changes; generation
/// #412 still current (1,152 files)" over a store whose every row came from
/// `extract-v23`, and the failure only surfaced on the *next* build, as a
/// refusal with no obvious cause.
///
/// Found by the churn sweep above, not by review: seed 3 happened to rewrite a
/// file with the contents it already had.
#[test]
fn an_unchanged_tree_over_an_aged_store_is_still_rebuilt() {
    let root = crate::testdir::create("unchanged-aged");
    write_fixture(&root.join("src"), 20);
    build(&root);

    drop_stored_edges(&root, "src/hub.py", 3);
    age_stored_payloads(&root, Some("0.0.9:extract-v1"));

    // Not one byte of the tree changes.
    build(&root);

    let scratch = crate::testdir::create("unchanged-aged-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &scratch),
        "an unchanged tree over an aged store must be rebuilt, not declared current"
    );

    let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
    let aged: i64 = conn
        .query_row(
            "SELECT count(*) FROM generation_files
             WHERE generation_id = (SELECT max(id) FROM generations)
               AND analyzer_version = '0.0.9:extract-v1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(aged, 0, "no row written by the older kernel may survive");

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

/// Resolver changes need the same generation invalidation as extractor changes.
/// A v49 store can otherwise keep an incorrectly explained local import forever
/// because unchanged source returns before resolution runs.
#[test]
fn an_unchanged_v49_generation_recomputes_attribution_after_upgrade() {
    assert_unchanged_attribution_upgrade(
        "49",
        "src/use.py",
        "from .missing import len\ndef run(rows):\n    return len(rows)\n",
        "len",
        "builtin",
        "unresolved",
    );
}

#[test]
fn an_unchanged_v50_generation_recomputes_captured_receiver_attribution_after_upgrade() {
    assert_unchanged_attribution_upgrade(
        "50",
        "src/use.ts",
        // `Math: number` shadows the host global `Math`; since PR #587 (wave 12),
        // `Math.toFixed()` on a typed `number` parameter classifies as `builtin`
        // rather than `host_global`.
        "export function outer(Math: number) {\n\
         function inner() { return Math.toFixed(); }\n\
         return inner();\n}\n\
         export class Numberish {\n  toFixed() { return ''; }\n}\n",
        "toFixed",
        "host_global",
        "builtin",
    );
}

fn assert_unchanged_attribution_upgrade(
    old_version: &str,
    relative_path: &str,
    source: &str,
    callee: &str,
    old_class: &str,
    expected_class: &str,
) {
    let root = std::env::temp_dir().join(format!(
        "devmap-v{old_version}-attribution-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join(relative_path), source).unwrap();
    build(&root);
    let before = {
        let store = devmap_store::Store::open(db_path(&root)).unwrap();
        store.latest_generation_id().unwrap().unwrap()
    };
    {
        let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
        let correct: i64 = conn.query_row(
            "SELECT count(*) FROM generation_unresolved WHERE generation_id = (SELECT max(id) FROM generations) AND callee_name = ?1 AND classification = ?2",
            [callee, expected_class], |row| row.get(0),
        ).unwrap();
        assert!(
            correct > 0,
            "fixture must first observe the repaired source classification"
        );
        conn.execute(
            "UPDATE file_payloads SET analyzer_version = ?1",
            [format!("0.2.0:extract-v{old_version}")],
        )
        .unwrap();
        // Schema v22 interns both halves of the ledger row: the row carries a
        // `classification_id` into `unresolved_texts` and a `source_file_id`
        // into `paths`, not the two texts. Planting an old classification
        // therefore means interning its text first and pointing the row at it,
        // and matching the file through its path id. The fixture is unchanged
        // in intent -- it still writes one wrong live classification and still
        // requires the rebuild to recompute it.
        conn.execute_batch(v45_shape::PLANT_BY_V45_NAMES).unwrap();
        conn.execute(
            "INSERT INTO unresolved_texts (text) VALUES (?1)",
            [old_class],
        )
        .unwrap();
        let changed = conn
            .execute(
                "UPDATE ledger_rows \
             SET classification_id = (SELECT id FROM unresolved_texts WHERE text = ?1) \
             WHERE callee_id = (SELECT id FROM symbol_texts WHERE text = ?2) \
               AND source_file_id = (SELECT id FROM paths WHERE path = ?3) \
               AND valid_to IS NULL",
                [old_class, callee, relative_path],
            )
            .unwrap();
        assert!(
            changed > 0,
            "fixture must preserve an old incorrectly explained call"
        );
    }

    build(&root);
    assert_eq!(
        std::fs::read_to_string(root.join(relative_path)).unwrap(),
        source
    );
    {
        let store = devmap_store::Store::open(db_path(&root)).unwrap();
        assert!(
            store.latest_generation_id().unwrap().unwrap() > before,
            "unchanged source must not reuse a v{old_version} generation after attribution semantics change"
        );
        assert!(store.latest_generation_payload_is_current().unwrap());
        let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
        let (remaining, wrong): (i64, i64) = conn.query_row(
            "SELECT count(*), count(CASE WHEN classification <> ?2 THEN 1 END) FROM generation_unresolved WHERE generation_id = (SELECT max(id) FROM generations) AND callee_name = ?1",
            [callee, expected_class], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert!(
            remaining > 0,
            "the upgrade must retain the attribution site"
        );
        assert_eq!(
            wrong, 0,
            "the upgrade must recompute the source classification for {callee}"
        );
    }
    let scratch = std::env::temp_dir().join(format!(
        "devmap-v{old_version}-attribution-cold-{}",
        std::process::id()
    ));
    assert_eq!(
        generation(&root),
        cold_generation(&root, &scratch),
        "upgraded unchanged state must equal a fresh build's graph and analysis"
    );
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&scratch);
}

fn build_with(root: &std::path::Path, extra: &[&str]) -> String {
    let mut args = vec!["build", "."];
    args.extend_from_slice(extra);
    let out = Command::new(devmap())
        .args(&args)
        .current_dir(root)
        .output()
        .expect("devmap build");
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn build_text(root: &std::path::Path) -> String {
    build_with(root, &[])
}

fn scratch(label: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("devmap-incr-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

/// Twenty modules that do not mention each other, plus a hub that names only
/// `caller_0` and `caller_1`. Editing `mod_19` changes no name any other file
/// mentions, so the affected closure is that one file.
fn write_independent_tree(root: &std::path::Path) {
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    for index in 0..20 {
        std::fs::write(
            src.join(format!("mod_{index}.py")),
            format!(
                "def leaf_{index}():\n    return {index}\n\n\ndef caller_{index}():\n    return leaf_{index}()\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        src.join("hub.py"),
        "from mod_0 import caller_0\nfrom mod_1 import caller_1\n\n\ndef hub():\n    return caller_0() + caller_1()\n",
    )
    .unwrap();
}

fn edit_last_module(root: &std::path::Path) {
    std::fs::write(
        root.join("src/mod_19.py"),
        "def leaf_19():\n    return 19\n\n\ndef caller_19():\n    return leaf_19() + 1\n",
    )
    .unwrap();
}

fn reuse_dir(root: &std::path::Path) -> std::path::PathBuf {
    devmap_extract::paths::state_dir(root)
        .join(devmap_resolve::resolver::resolution_reuse_dir_name())
}

/// A reuse blob's JSON, decoded from its zstd frame by the store's codec.
fn read_blob(path: &std::path::Path) -> serde_json::Value {
    let frame = std::fs::read(path).unwrap();
    let json = devmap_store::inflate_json_frame(&frame, &path.display().to_string()).unwrap();
    serde_json::from_str(&json).unwrap()
}

/// Write `value` as a reuse blob, in the frame a build writes.
fn write_blob(path: &std::path::Path, value: &serde_json::Value) {
    let frame = devmap_store::compress_json_frame(&value.to_string()).unwrap();
    std::fs::write(path, frame).unwrap();
}

fn blob_for(root: &std::path::Path, file_path: &str) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let hex = format!("{:x}", Sha256::digest(file_path.as_bytes()));
    let path = reuse_dir(root).join(format!("{hex}.json.zst"));
    assert!(
        path.is_file(),
        "expected reuse blob for {file_path} at {}; dir was {:?}",
        path.display(),
        std::fs::read_dir(reuse_dir(root))
            .map(|entries| entries
                .map(|entry| entry.unwrap().file_name())
                .collect::<Vec<_>>())
            .ok()
    );
    path
}

fn assert_matches_cold(root: &std::path::Path) {
    let incremental_analysis = analysis(root);
    let incremental_graph = graph(root);
    let incremental_dead = dead(root);
    std::fs::remove_dir_all(devmap_extract::paths::state_dir(root)).unwrap();
    build(root);
    assert_eq!(incremental_graph, graph(root));
    assert_eq!(incremental_dead, dead(root));
    assert_eq!(incremental_analysis, analysis(root));
}

/// `#[cfg(test)]` on a `mod` declaration decides the scope of another file. An
/// edit that adds or removes it must reach that file's dead rows, and those of
/// the modules it declares, though neither changed.
#[test]
fn an_edit_of_a_test_only_mod_declaration_reaches_the_files_it_mounts() {
    let root = scratch("test-mod");
    write_independent_tree(&root);
    let krate = root.join("crate/src");
    std::fs::create_dir_all(krate.join("suite")).unwrap();
    std::fs::write(
        root.join("crate/Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    let lib = krate.join("lib.rs");
    let plain = "mod suite;\npub fn entry() -> u32 { 1 }\n";
    let gated = format!("#[cfg(test)]\n{plain}");
    std::fs::write(&lib, plain).unwrap();
    std::fs::write(
        krate.join("suite/mod.rs"),
        "mod helpers;\nfn unused_in_suite() -> u32 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        krate.join("suite/helpers.rs"),
        "fn unused_in_helpers() -> u32 { 1 }\n",
    )
    .unwrap();
    build(&root);
    let before = dead(&root);
    std::fs::write(&lib, &gated).unwrap();
    build(&root);
    assert_ne!(before, dead(&root), "the gate must change the dead rows");
    let gated_rows = dead(&root);
    assert_matches_cold(&root);
    std::fs::write(&lib, plain).unwrap();
    build(&root);
    assert_ne!(
        gated_rows,
        dead(&root),
        "removing the gate must change them back"
    );
    assert_matches_cold(&root);

    let _ = std::fs::remove_dir_all(&root);
}

/// What `from m import *` binds is decided by the `__all__` of another file, and
/// an edit of that list must reach the importer, which did not change.
#[test]
fn an_edit_of_a_literal_all_reaches_the_star_importers() {
    let root = scratch("literal-all");
    write_independent_tree(&root);
    let module = |all: &str| {
        format!(
            "{all}\n\n\ndef first_name():\n    return 1\n\n\ndef second_name():\n    return 2\n"
        )
    };
    let names = root.join("src/names.py");
    std::fs::write(&names, module("__all__ = ['first_name']")).unwrap();
    std::fs::write(
        root.join("src/reader.py"),
        "from names import *\n\n\ndef read():\n    return first_name() + second_name()\n",
    )
    .unwrap();
    let bound = |root: &std::path::Path| {
        ["first_name", "second_name"].map(|name| {
            let edge = format!("src/reader.py::read>src/names.py::{name}:Calls");
            graph(root).iter().any(|row| row.starts_with(&edge))
        })
    };
    build(&root);
    assert_eq!(bound(&root), [true, false], "cold: {:?}", graph(&root));
    for (all, expected) in [
        ("__all__ = ['first_name', 'second_name']", [true, true]),
        ("__all__ = ['second_name']", [false, true]),
        ("__all__ = [n for n in dir()]", [true, true]),
        ("__all__ = ['first_name']", [true, false]),
        ("", [true, true]),
    ] {
        std::fs::write(&names, module(all)).unwrap();
        build(&root);
        assert_eq!(bound(&root), expected, "{all}: {:?}", graph(&root));
        // Keep the incremental chain: the cold build is made in a copy.
        let cold = scratch("literal-all-cold");
        assert_eq!(generation(&root), cold_generation(&root, &cold), "{all}");
        let _ = std::fs::remove_dir_all(&cold);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A name's letter case, whether its declaration is a trigger, and the keys of a
/// const object are decided in one file and read from others. Each step edits
/// only the declaring file, and the build after it is the one a cold build makes.
#[test]
fn an_edit_of_a_folded_name_a_trigger_or_a_const_key_reaches_its_readers() {
    let root = scratch("folded-names");
    write_independent_tree(&root);
    let write = |path: &str, text: &str| std::fs::write(root.join("src").join(path), text).unwrap();
    write(
        "calls.sql",
        "CREATE FUNCTION g(n int) RETURNS int AS $$ SELECT ADD_ONE(n); $$ LANGUAGE sql;\n\
         CREATE TRIGGER touch BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION public.touch();\n",
    );
    write("main.ps1", "function Go { Get-Service }\n");
    write(
        "screen.ts",
        "import { theme } from './theme';\n\
         export function paint(k: string) { return [theme.ink, (theme as any)[k]]; }\n",
    );
    let function = |name: &str| {
        format!("CREATE FUNCTION {name}(n int) RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql;\n")
    };
    let trigger = |name: &str| {
        format!("CREATE TRIGGER {name} BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION f();\n")
    };
    let steps: [(&str, String, &str, bool); 13] = [
        (
            "names.sql",
            function("add_one"),
            "calls.sql::g>src/names.sql::add_one",
            true,
        ),
        (
            "names.sql",
            trigger("add_one"),
            "calls.sql::g>src/names.sql::add_one",
            false,
        ),
        (
            "names.sql",
            function("Add_One"),
            "calls.sql::g>src/names.sql::Add_One",
            true,
        ),
        (
            "names.sql",
            function("Add_One") + &function("add_ONE"),
            "calls.sql::g>src/names.sql::Add_One",
            false,
        ),
        (
            "names.sql",
            function("touch"),
            "calls.sql::touch>src/names.sql::touch",
            true,
        ),
        (
            "names.sql",
            function("touch") + &trigger("touch"),
            "calls.sql::touch>src/names.sql::touch",
            true,
        ),
        (
            "names.sql",
            trigger("touch"),
            "calls.sql::touch>src/names.sql::touch",
            false,
        ),
        (
            "lib.ps1",
            "function get-service { return 1 }\n".into(),
            "main.ps1::Go>src/lib.ps1::get-service",
            true,
        ),
        (
            "lib.ps1",
            "function get-other { return 1 }\n".into(),
            "main.ps1::Go>src/lib.ps1::get-service",
            false,
        ),
        (
            "theme.ts",
            "export const theme = { ink: '#000', paper: '#fff' };\n".into(),
            "screen.ts::paint>src/theme.ts::theme.ink",
            true,
        ),
        (
            "theme.ts",
            "const theme = { ink: '#000', paper: '#fff' };\nexport { theme };\n".into(),
            "screen.ts::paint>src/theme.ts::theme.ink",
            true,
        ),
        (
            "theme.ts",
            "export const theme = { paper: '#fff' };\n".into(),
            "screen.ts::paint>src/theme.ts::theme.ink",
            false,
        ),
        (
            "theme.ts",
            "export const theme = { ink() {}, ink: '#000' };\n".into(),
            "screen.ts::paint>src/theme.ts::theme.ink",
            // The key is one symbol, the method; a read of the later value is open.
            false,
        ),
    ];
    build(&root);
    for (step, (path, text, edge, bound)) in steps.iter().enumerate() {
        write(path, text);
        build(&root);
        let edge = format!("src/{edge}:");
        assert_eq!(
            graph(&root).iter().any(|row| row.starts_with(&edge)),
            *bound,
            "step {step}, {edge}: {:?}",
            graph(&root)
        );
        let cold = scratch("folded-names-cold");
        assert_eq!(
            generation(&root),
            cold_generation(&root, &cold),
            "step {step}"
        );
        let _ = std::fs::remove_dir_all(&cold);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A stylesheet has no calls to lose, and a const table past the symbol ceiling
/// loses its own tail: the build that adds, moves and removes them is a cold one.
#[test]
fn an_edit_of_a_stylesheet_or_an_oversized_const_table_matches_a_cold_build() {
    let root = scratch("css-table");
    write_independent_tree(&root);
    let write = |path: &str, text: &str| std::fs::write(root.join("src").join(path), text).unwrap();
    let table = |keys: usize| {
        let mut text = String::from("export const TABLE = {\n");
        for key in 0..keys {
            text.push_str(&format!("  k{key}: {key},\n"));
        }
        text + "};\nexport function kept() { return TABLE.k1; }\n"
    };
    write(
        "reader.ts",
        "import { TABLE } from './table';\nexport const last = () => TABLE.k20010;\n",
    );
    write(
        "site.css",
        ":root { --ink: red; }\n.a { color: var(--ink); }\n",
    );
    build(&root);
    for (step, (path, text)) in [
        (
            "site.css",
            ":root { --ink: rgb(1, 2, 3); }\n.a { background: url(x.png); color: var(--ink); }\n"
                .to_string(),
        ),
        ("table.ts", table(20_050)),
        ("table.ts", table(3)),
        ("table.ts", format!("// moved\n{}", table(20_050))),
        ("site.css", ".a { width: calc(1px + 2px); }\n".to_string()),
    ]
    .into_iter()
    .enumerate()
    {
        write(path, &text);
        build(&root);
        let cold = scratch("css-table-cold");
        assert_eq!(
            generation(&root),
            cold_generation(&root, &cold),
            "step {step}"
        );
        let _ = std::fs::remove_dir_all(&cold);
    }
    assert!(
        graph(&root)
            .iter()
            .any(|row| row.starts_with("src/table.ts::kept>src/table.ts::TABLE.k1:")),
        "an oversized table keeps its file"
    );
    assert!(
        !graph(&root).iter().any(|row| row.contains("TABLE.k20010")),
        "a dropped key is bound by nothing"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// A contract artifact's node belongs to no source file, so an incremental
/// build that reloads the graph file by file has to put it back.
#[test]
fn an_edit_keeps_the_contract_nodes() {
    let root = scratch("contract-node-edit");
    write_independent_tree(&root);
    let protocols = root.join("protocols/example");
    std::fs::create_dir_all(&protocols).unwrap();
    std::fs::write(protocols.join("wire.v1.json"), r#"{"$id": "wire/v1"}"#).unwrap();
    std::fs::write(
        root.join("src/reader.py"),
        "def read():\n    return open('protocols/example/wire.v1.json')\n",
    )
    .unwrap();
    build(&root);
    let nodes = |root: &std::path::Path| {
        let conn = rusqlite::Connection::open(db_path(root)).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM edge_rows
              WHERE valid_to IS NULL AND edge_kind = 'Defines'
                AND source_symbol = 'contract:protocols/example/wire.v1.json'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap()
    };
    assert_eq!(
        nodes(&root),
        1,
        "fixture precondition: a clean build has it"
    );

    // A new function changes the graph, so the whole corpus is reloaded.
    std::fs::write(
        root.join("src/mod_19.py"),
        "def leaf_19():\n    return 19\n\n\ndef added():\n    return leaf_19()\n",
    )
    .unwrap();
    let out = Command::new(devmap())
        .args(["build", ".", "--json"])
        .current_dir(&root)
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["delta_index_used"], true,
        "fixture precondition: the build under test is incremental"
    );
    assert_eq!(nodes(&root), 1);
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// A one-file edit of an independent module must not re-resolve the other files.
///
/// The cold build and the edit are the same tree the analysis-equivalence
/// fixture uses: twenty modules that do not mention each other, plus a hub
/// that names only `caller_0` and `caller_1`. Editing `mod_19` changes no
/// name any other file mentions, so the affected closure is that one file.
/// Re-resolving the other twenty and handing analysis only the new edges are
/// the two failures this guards: the first is the cost, the second is the
/// 433-versus-14 dead-code bug.
#[test]
fn an_incremental_edit_resolves_only_the_affected_file() {
    let root = scratch("resolve");
    write_independent_tree(&root);

    let cold = build_text(&root);
    assert!(
        cold.contains("Resolved 21 of 21 files"),
        "a cold build resolves every file; output was:\n{cold}"
    );
    let db = db_path(&root);
    let written = std::fs::metadata(&db).unwrap().modified().unwrap();
    let again = build_text(&root);
    assert!(
        again.contains("still current"),
        "an unchanged tree returns before resolve; output was:\n{again}"
    );
    assert!(
        !again.contains("Resolved "),
        "an unchanged tree must not resolve; output was:\n{again}"
    );
    assert_eq!(
        written,
        std::fs::metadata(&db).unwrap().modified().unwrap(),
        "an unchanged tree must not rewrite the store or reuse state"
    );

    edit_last_module(&root);
    let edited = build_text(&root);
    assert!(
        edited.contains("Resolved 1 of 21 files"),
        "one edited file must be the only file resolved; output was:\n{edited}"
    );
    assert_matches_cold(&root);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_missing_reuse_blob_resolves_that_file_and_keeps_the_rest() {
    let root = scratch("missing-blob");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    std::fs::remove_file(blob_for(&root, "src/mod_0.py")).unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 2 of 21 files"),
        "the edited file and the file whose blob is gone are resolved; output was:\n{edited}"
    );
    assert!(
        edited.contains("src/mod_0.py is a miss"),
        "a missing blob is a miss that names the error; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// The cache was 168 MB of plain JSON for this repository's 1,297 files, more
/// than the graph store. Each blob is now that JSON in a checksummed zstd frame,
/// in a directory named for the encoding as well as the epoch, and a build
/// removes the plain-JSON directory an older binary left.
///
/// The plain-JSON directory must go, not sit beside the new one: an older
/// binary building again would rebind it to its own generation, and the two
/// encodings can never share one `generation.json`.
#[test]
fn the_reuse_cache_is_written_as_checksummed_frames_and_the_plain_json_one_is_removed() {
    let root = scratch("frames");
    write_independent_tree(&root);
    let legacy = devmap_extract::paths::state_dir(&root).join(format!(
        "resolution-reuse-{}",
        devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH
    ));
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("generation.json"), b"{\"generation_id\":1}").unwrap();
    build_with(&root, &["--lsp"]);

    assert!(
        !legacy.exists(),
        "the plain-JSON directory {} is removed",
        legacy.display()
    );
    let mut blobs = 0;
    for entry in std::fs::read_dir(reuse_dir(&root)).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        if name == "budget.json" || name == "generation.json" {
            continue;
        }
        assert!(
            name.ends_with(".json.zst"),
            "{name}: every blob is a zstd frame"
        );
        let frame = std::fs::read(&path).unwrap();
        assert_eq!(
            &frame[..4],
            &[0x28, 0xB5, 0x2F, 0xFD],
            "{name} starts with the zstd magic number"
        );
        // Frame header descriptor bit 2: the content checksum is present.
        assert_ne!(frame[4] & 0b100, 0, "{name} carries a content checksum");
        let value = read_blob(&path);
        assert!(
            value["content_hash"].is_u64(),
            "{name} decodes to a resolution"
        );
        blobs += 1;
    }
    assert_eq!(blobs, 21, "one blob per resolved file");

    // A frame that is intact but holds broken JSON is a miss, like a damaged frame.
    let broken = devmap_store::compress_json_frame("{").unwrap();
    std::fs::write(blob_for(&root, "src/mod_1.py"), broken).unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 2 of 21 files") && edited.contains("src/mod_1.py is a miss"),
        "a frame of broken JSON is resolved instead of reused; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_corrupt_reuse_blob_is_a_miss_and_the_graph_matches_cold() {
    let root = scratch("corrupt-blob");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    std::fs::write(blob_for(&root, "src/mod_1.py"), b"{").unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 2 of 21 files"),
        "a corrupt blob is resolved instead of reused; output was:\n{edited}"
    );
    assert!(
        edited.contains("src/mod_1.py is a miss"),
        "the parse error is in the diagnostic; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_tampered_reuse_hash_resolves_that_file() {
    let root = scratch("tampered-hash");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let blob = blob_for(&root, "src/mod_2.py");
    let mut value = read_blob(&blob);
    value["content_hash"] = serde_json::json!(1);
    write_blob(&blob, &value);
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 2 of 21 files"),
        "a blob whose content hash does not match the file is resolved; output was:\n{edited}"
    );
    assert!(
        edited.contains("does not match the file"),
        "the hash mismatch is in the diagnostic; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// Documents a hazard without fixing it: a reuse blob is checked only against the
/// file's content hash and the budget receipt, not against which resolver wrote
/// it, so a blob written under older resolution rules is reused as-is by a newer
/// binary. A build that changes what the resolver decides must therefore move
/// `RESOLUTION_REUSE_EPOCH` (which renames the reuse directory) together with
/// `EXTRACTION_SCHEMA_VERSION`; the wave-3 schema bump is that fix point. This
/// asserts today's behaviour and moves no key: when the epoch moves, the doctored
/// blob below lives in the old directory and the file is resolved, so this test
/// must then be changed to assert that.
#[test]
fn a_reuse_blob_written_under_other_rules_is_reused_today() {
    let root = scratch("old-rules");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let blob = blob_for(&root, "src/mod_2.py");
    let mut value = read_blob(&blob);
    let edge = value["edges"]
        .as_array_mut()
        .and_then(|edges| edges.iter_mut().find(|edge| edge["edge_kind"] == "Calls"))
        .expect("mod_2 holds a call edge");
    edge["target_symbol"] = serde_json::json!("src/mod_2.py::decided_by_older_rules");
    write_blob(&blob, &value);
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 1 of 21 files"),
        "the blob's content hash still matches, so mod_2 is not resolved; output was:\n{edited}"
    );
    assert!(
        graph(&root)
            .iter()
            .any(|row| row.contains("decided_by_older_rules")),
        "the edge an older resolver wrote is carried into the new generation"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_capped_previous_generation_is_not_reused() {
    let root = scratch("capped");
    write_independent_tree(&root);
    let capped = build_with(&root, &["--resolve-candidate-visits", "1"]);
    assert!(
        capped.contains("Resolved 21 of 21 files"),
        "the capped build still resolves every file; output was:\n{capped}"
    );
    edit_last_module(&root);
    let edited = build_with(&root, &[]);
    assert!(
        edited.contains("Resolved 21 of 21 files"),
        "a previous cap, or a receipt written under other limits, must not reuse; output was:\n{edited}"
    );
    assert!(
        !edited.contains("Resolved 1 of 21 files"),
        "the one-file reuse line must not appear; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_odd_path_is_cached_under_its_sha256_name() {
    let root = scratch("odd-path");
    write_independent_tree(&root);
    let src = root.join("src");
    std::fs::write(src.join("odd name.py"), "def odd():\n    return 1\n").unwrap();
    std::fs::write(src.join("модуль.py"), "def модуль():\n    return 2\n").unwrap();
    let cold = build_with(&root, &["--lsp"]);
    assert!(
        cold.contains("Resolved 23 of 23 files"),
        "the odd paths are part of the cold resolve; output was:\n{cold}"
    );
    let odd = blob_for(&root, "src/odd name.py");
    let unicode = blob_for(&root, "src/модуль.py");
    assert!(
        !odd.display().to_string().contains("odd name"),
        "the cache filename is the hash, not the path"
    );
    assert!(
        !unicode.display().to_string().contains("модуль"),
        "the cache filename is the hash, not the path"
    );
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 1 of 23 files"),
        "the odd paths stay reused when another file changes; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn full_builds_do_not_reuse_and_lsp_builds_reuse_unchanged_files() {
    let root = scratch("full-lsp");
    write_independent_tree(&root);
    build_text(&root);
    edit_last_module(&root);
    let full = build_with(&root, &["--full", "--lsp"]);
    assert!(
        full.contains("Resolved 21 of 21 files"),
        "--full resolves every file; output was:\n{full}"
    );
    std::fs::write(
        root.join("src/mod_19.py"),
        "def leaf_19():\n    return 19\n\n\ndef caller_19():\n    return leaf_19() + 2\n",
    )
    .unwrap();
    let lsp = build_with(&root, &["--lsp"]);
    assert!(
        lsp.contains("Resolved 1 of 21 files"),
        "incremental --lsp must reuse unchanged files without eligible unresolved sites; output was:\n{lsp}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[test]
fn incremental_lsp_build_reuses_cached_lsp_edges_and_matches_cold() {
    use std::os::unix::fs::PermissionsExt;

    let scratch_dir = scratch("lsp-reuse-equiv");
    let root = scratch_dir.join("repo");
    let bin = scratch_dir.join("bin");
    let log = scratch_dir.join("queries.log");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(&bin).unwrap();

    // Target defines Engine.run; two callers invoke untyped `e.run()`.
    std::fs::write(
        root.join("src/engine.py"),
        "class Engine:\n    def run(self):\n        return 1\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/caller_a.py"),
        "def invoke_a(e):\n    return e.run()\n",
    )
    .unwrap();
    std::fs::write(
        root.join("src/caller_b.py"),
        "def invoke_b(e):\n    return e.run()\n",
    )
    .unwrap();

    // Fake pyright binary outside the repo that logs every textDocument/definition
    // URI it is asked about and points it to `src/engine.py` line 1, col 8 (`run`).
    let engine_uri = format!(
        "file://{}",
        root.canonicalize().unwrap().join("src/engine.py").display()
    );
    let script = format!(
        r#"#!/bin/sh
LOG="{log}"
TARGET="{engine_uri}"
while IFS= read -r line; do
  line=$(printf '%s' "$line" | tr -d '\r')
  case "$line" in
    Content-Length:*) len=$(printf '%s' "$line" | sed 's/Content-Length:[[:space:]]*//') ;;
    "") break ;;
  esac
done
while true; do
  [ -z "$len" ] && exit 0
  body=$(dd bs=1 count="$len" 2>/dev/null)
  case "$body" in
    *'"method":"exit"'*) exit 0 ;;
  esac
  id=$(printf '%s' "$body" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  if [ -n "$id" ]; then
    case "$body" in
      *'"method":"initialize"'*)
        resp='{{"jsonrpc":"2.0","id":'"$id"',"result":{{"capabilities":{{}},"serverInfo":{{"name":"fake-pyright","version":"1.0.0"}}}}}}' ;;
      *'"method":"textDocument/definition"'*)
        printf '%s\n' "$body" >> "$LOG"
        resp='{{"jsonrpc":"2.0","id":'"$id"',"result":[{{"uri":"'"$TARGET"'","range":{{"start":{{"line":1,"character":8}},"end":{{"line":1,"character":11}}}}}}]}}' ;;
      *)
        resp='{{"jsonrpc":"2.0","id":'"$id"',"result":null}}' ;;
    esac
    printf 'Content-Length: %s\r\n\r\n%s' "$(printf '%s' "$resp" | wc -c | tr -d ' ')" "$resp"
  fi
  len=""
  while IFS= read -r line; do
    line=$(printf '%s' "$line" | tr -d '\r')
    case "$line" in
      Content-Length:*) len=$(printf '%s' "$line" | sed 's/Content-Length:[[:space:]]*//') ;;
      "") break ;;
    esac
  done
done
"#,
        log = log.display(),
        engine_uri = engine_uri,
    );
    let pyright = bin.join("pyright");
    std::fs::write(&pyright, script).unwrap();
    std::fs::set_permissions(&pyright, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path_env = format!("{}:/usr/bin:/bin", bin.display());
    let run_lsp_build = |dir: &std::path::Path, extra: &[&str]| -> String {
        let mut cmd = Command::new(devmap());
        cmd.args(["build", ".", "--lsp"])
            .args(extra)
            .current_dir(dir)
            .env("PATH", &path_env);
        let out = cmd.output().expect("devmap build --lsp");
        assert!(
            out.status.success(),
            "devmap build --lsp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    };

    // 1. Cold `--lsp` build queries both caller_a.py and caller_b.py.
    let cold_first = run_lsp_build(&root, &[]);
    assert!(
        cold_first.contains("Resolved 3 of 3 files"),
        "cold --lsp build resolves all files; output:\n{cold_first}"
    );
    let first_log = std::fs::read_to_string(&log).unwrap();
    assert!(first_log.contains("caller_a.py"), "log:\n{first_log}");
    assert!(first_log.contains("caller_b.py"), "log:\n{first_log}");

    // 2. Clear query log, edit only caller_b.py, and run incremental `--lsp`.
    std::fs::write(&log, "").unwrap();
    std::fs::write(
        root.join("src/caller_b.py"),
        "def invoke_b(e):\n    # edited\n    return e.run()\n",
    )
    .unwrap();
    let incr = run_lsp_build(&root, &[]);
    assert!(
        incr.contains("Resolved 1 of 3 files"),
        "incremental --lsp must reuse unchanged engine.py and caller_a.py; output:\n{incr}"
    );
    let second_log = std::fs::read_to_string(&log).unwrap();
    assert!(
        !second_log.contains("caller_a.py"),
        "unchanged caller_a.py must be served from LSP reuse cache, not re-queried:\n{second_log}"
    );
    assert!(
        second_log.contains("caller_b.py"),
        "edited caller_b.py must be queried against the language server:\n{second_log}"
    );

    let incr_edges = graph(&root);
    let incr_analysis = analysis(&root);
    let stored_lsp_edges = devmap_store::Store::open(db_path(&root))
        .unwrap()
        .latest_edges(0.0)
        .unwrap()
        .into_iter()
        .filter(|e| e.resolution.as_deref() == Some("LanguageServer"))
        .count();
    assert_eq!(
        stored_lsp_edges, 2,
        "both caller_a and caller_b must carry LanguageServer edges: {incr_edges:#?}"
    );

    // 3. Cold `--full --lsp` build on the identical tree must match edges & analysis.
    let _ = run_lsp_build(&root, &["--full"]);
    let cold_edges = graph(&root);
    let cold_analysis = analysis(&root);
    assert_eq!(
        incr_edges, cold_edges,
        "incremental --lsp edges must match cold --lsp edges"
    );
    assert_eq!(
        incr_analysis, cold_analysis,
        "incremental --lsp analysis must match cold --lsp analysis"
    );

    let _ = std::fs::remove_dir_all(&scratch_dir);
}

#[test]
fn lsp_build_json_reports_skipped_languages_for_uncovered_files() {
    let root = scratch("lsp-skipped-json");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("src/app.php"),
        "<?php\nfunction run($svc) {\n    return $svc->execute();\n}\n",
    )
    .unwrap();

    let out = Command::new(devmap())
        .args(["build", ".", "--lsp", "--json"])
        .current_dir(&root)
        .output()
        .expect("devmap build --lsp --json");
    assert!(
        out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid build JSON");
    let skipped = parsed["lsp"]["skipped_languages"]
        .as_array()
        .expect("lsp.skipped_languages array");
    assert!(
        skipped
            .iter()
            .any(|row| row["language"].as_str() == Some("php")
                && row["files"].as_u64() == Some(1)
                && row["sites"].as_u64().unwrap_or(0) >= 1),
        "expected php in lsp.skipped_languages, got: {skipped:?}"
    );
    assert_eq!(
        parsed["lsp"]["sites_shadowed"].as_u64(),
        Some(0),
        "{}",
        parsed["lsp"]
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn an_oversized_reuse_blob_is_a_miss() {
    let root = scratch("oversize");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let blob = blob_for(&root, "src/mod_3.py");
    let file = std::fs::File::create(&blob).unwrap();
    file.set_len(32 * 1024 * 1024 + 1).unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 2 of 21 files"),
        "a blob over the size cap is resolved instead of read; output was:\n{edited}"
    );
    assert!(
        edited.contains("over the"),
        "the size cap is in the diagnostic; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_corrupt_budget_receipt_resolves_every_file() {
    let root = scratch("corrupt-receipt");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    std::fs::write(reuse_dir(&root).join("budget.json"), b"{{").unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 21 of 21 files"),
        "a corrupt receipt resolves every file; output was:\n{edited}"
    );
    assert!(
        edited.contains("is not a budget receipt"),
        "the receipt error is in the diagnostic; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// Every blob of the current epoch, copied to `resolution-reuse-<other>` with
/// its edges emptied: what a store left by a resolver of another epoch holds, if
/// that resolver found nothing. Returns the directory and how many edges it hid.
fn plant_blobs_of_another_epoch(
    root: &std::path::Path,
    other: &str,
) -> (std::path::PathBuf, usize) {
    let planted = devmap_extract::paths::state_dir(root).join(format!("resolution-reuse-{other}"));
    std::fs::create_dir_all(&planted).unwrap();
    let mut hidden = 0;
    for entry in std::fs::read_dir(reuse_dir(root)).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name == "budget.json" || name == "generation.json" {
            std::fs::copy(entry.path(), planted.join(&name)).unwrap();
            continue;
        }
        let mut blob = read_blob(&entry.path());
        hidden += blob["edges"].as_array().unwrap().len();
        blob["edges"] = serde_json::json!([]);
        write_blob(&planted.join(&name), &blob);
    }
    (planted, hidden)
}

/// Criterion 7 of ft-c1d8cb8e, first half: the epoch directory is the only door
/// to a reuse blob. After an epoch move (the old blobs sit under another epoch's
/// name and the current directory is gone) a build reads none of them: it
/// resolves every file, equals a cold build, and removes the old directory.
///
/// This is a guard that the door holds, so it passes on a tree that never had
/// the stale-edge defect. It does not catch a resolver rules change made
/// WITHOUT moving the epoch; that needs the edge-set digest pin.
#[test]
fn an_epoch_move_discards_every_older_blob() {
    let root = scratch("epoch-move");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let (planted, hidden) = plant_blobs_of_another_epoch(&root, "0-older");
    assert!(
        hidden > 0,
        "fixture precondition: the doctored blobs hide real edges"
    );
    std::fs::remove_dir_all(reuse_dir(&root)).unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 21 of 21 files"),
        "no blob outside the current epoch directory may be read; output was:\n{edited}"
    );
    assert!(!planted.exists(), "the older epoch's directory is removed");
    assert!(
        reuse_dir(&root).is_dir(),
        "the build wrote the current epoch's blobs"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// Same door, other direction: an older epoch's directory sitting BESIDE an
/// intact current one is never consulted either. The current blobs are reused
/// (only the edited file is resolved), the doctored ones are not, and the graph equals cold.
#[test]
fn a_blob_beside_the_current_epoch_directory_is_never_read() {
    let root = scratch("epoch-beside");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let (planted, hidden) = plant_blobs_of_another_epoch(&root, "0-older");
    assert!(
        hidden > 0,
        "fixture precondition: the doctored blobs hide real edges"
    );
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 1 of 21 files"),
        "the current epoch's blobs are reused (only the edited file is resolved); output was:\n{edited}"
    );
    assert!(!planted.exists(), "the older epoch's directory is removed");
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Attack lane A (ft-87363ce5): the file-wide unreadable-insert veto through the
// real build, incremental and cache seams.
// ---------------------------------------------------------------------------

const ATK_HEAD: &str = "import sys\nfrom pathlib import Path\nROOT = Path(__file__).resolve().parent.parent\nsys.path.insert(0, str(ROOT / \"scripts\" / \"aws\"))\n";
const ATK_TAIL: &str = "import analyse_wave20 as a20\n\ndef test_it():\n    a20.spearman([], [])\n";
const ATK_MODULE: &str = "def spearman(xs, ys):\n    return 0.0\n";

fn atk_tree(name: &str) -> std::path::PathBuf {
    let root =
        std::env::temp_dir().join(format!("devmap-atk-syspath-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("scripts/aws")).unwrap();
    std::fs::write(root.join("scripts/aws/analyse_wave20.py"), ATK_MODULE).unwrap();
    root
}

fn atk_links_aws(root: &std::path::Path) -> bool {
    graph(root)
        .iter()
        .any(|row| row.contains("test_x.py") && row.contains("scripts/aws/analyse_wave20.py"))
}

/// Adding an unreadable module-level insert on an incremental build removes the
/// `sys.path`-derived link; removing it restores the link; each build equals a
/// cold build of the same tree.
#[test]
fn atk_an_edit_that_adds_or_removes_an_unreadable_insert_updates_the_link() {
    let root = atk_tree("edit");
    let file = root.join("scripts/test_x.py");
    std::fs::write(&file, format!("{ATK_HEAD}{ATK_TAIL}")).unwrap();
    build(&root);
    assert!(atk_links_aws(&root), "control: the readable insert links");

    std::fs::write(
        &file,
        format!("{ATK_HEAD}sys.path.insert(0, somewhere)\n{ATK_TAIL}"),
    )
    .unwrap();
    build(&root);
    let vetoed = graph(&root);
    assert!(
        !atk_links_aws(&root),
        "the unreadable insert did not veto: {vetoed:?}"
    );

    std::fs::write(&file, format!("{ATK_HEAD}{ATK_TAIL}")).unwrap();
    build(&root);
    assert!(
        atk_links_aws(&root),
        "removing the unreadable insert did not restore the link"
    );
    let incremental = graph(&root);

    std::fs::remove_dir_all(devmap_extract::paths::state_dir(&root)).unwrap();
    build(&root);
    assert_eq!(incremental, graph(&root), "incremental != cold");

    // The same through the explicit affected-files path.
    std::fs::write(
        &file,
        format!("{ATK_HEAD}sys.path.insert(0, somewhere)\n{ATK_TAIL}"),
    )
    .unwrap();
    let out = Command::new(devmap())
        .args(["build", ".", "--affected", "scripts/test_x.py"])
        .current_dir(&root)
        .output()
        .expect("devmap build --affected");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!atk_links_aws(&root), "--affected did not apply the veto");
    let affected = graph(&root);
    std::fs::remove_dir_all(devmap_extract::paths::state_dir(&root)).unwrap();
    build(&root);
    assert_eq!(affected, graph(&root), "--affected != cold");
    let _ = std::fs::remove_dir_all(&root);
}

/// A generation whose payloads carry the v99 identity is stale, is rebuilt, and
/// the rebuilt graph equals a cold one.
#[test]
fn atk_a_v99_generation_with_an_unreadable_insert_is_not_served_at_v100() {
    let root = atk_tree("v99");
    std::fs::write(
        root.join("scripts/test_x.py"),
        format!("{ATK_HEAD}sys.path.insert(0, somewhere)\n{ATK_TAIL}"),
    )
    .unwrap();
    build(&root);
    let fresh = graph(&root);
    let v99 = format!("{}:extract-v99", devmap_extract::cache::ANALYZER_VERSION);
    {
        let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
        assert!(age_payloads(&conn, Some(&v99)) > 0);
    }
    let store = devmap_store::Store::open(db_path(&root)).unwrap();
    assert!(!store.latest_generation_payload_is_current().unwrap());
    drop(store);
    build(&root);
    let store = devmap_store::Store::open(db_path(&root)).unwrap();
    assert!(store.latest_generation_payload_is_current().unwrap());
    drop(store);
    assert_eq!(graph(&root), fresh);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// ft-258f2788 criterion 2: the resolution-reuse cache is bound to the
// generation it was written for.
// ---------------------------------------------------------------------------

/// The independent tree plus `src/user.py`, which imports and calls
/// `later_defined` from `mod_5`, a name nothing defines yet.
///
/// The import is what makes the binding Python's own: an unimported bare name
/// in another module is not a global in Python, and the resolver abstains on
/// it (PR #186), so a cold build would bind nothing and the test would compare
/// two empty answers.
fn write_tree_with_an_unresolved_caller(root: &std::path::Path) {
    write_independent_tree(root);
    std::fs::write(
        root.join("src/user.py"),
        "from mod_5 import later_defined\n\n\ndef use():\n    return later_defined()\n",
    )
    .unwrap();
}

/// Commit a generation through the daemon's own drain that adds
/// `later_defined` to `mod_5.py`, a definition the unchanged `user.py` calls.
fn daemon_adds_the_definition(root: &std::path::Path) {
    let file = root.join("src/mod_5.py");
    let mut text = std::fs::read_to_string(&file).unwrap();
    text.push_str("\n\ndef later_defined():\n    return 5\n");
    std::fs::write(&file, text).unwrap();
    let store = devmap_store::Store::open(db_path(root)).unwrap();
    store
        .enqueue_pending_paths(&[file.to_string_lossy().into_owned()])
        .unwrap();
    let daemon = devmap_serve::Daemon::new(store, root.to_path_buf());
    assert_eq!(daemon.drain_pending_batch().unwrap(), 1);
}

fn has_edge_into_later_defined(root: &std::path::Path) -> bool {
    graph(root)
        .iter()
        .any(|row| row.starts_with("src/user.py::") && row.contains("later_defined"))
}

/// Build, drain a second generation that adds a definition an unchanged file
/// calls, edit a third file, build again: the graph is a cold build's.
#[test]
fn a_build_after_a_daemon_drain_equals_a_cold_build() {
    let root = scratch("drain-then-build");
    std::fs::create_dir_all(&root).unwrap();
    let root = root.canonicalize().unwrap();
    write_tree_with_an_unresolved_caller(&root);
    build_text(&root);
    assert!(
        !has_edge_into_later_defined(&root),
        "nothing defines it yet"
    );

    daemon_adds_the_definition(&root);
    edit_last_module(&root);
    let edited = build_text(&root);

    let cold_scratch = scratch("drain-then-build-cold");
    let cold = cold_generation(&root, &cold_scratch);
    assert!(
        cold.0
            .iter()
            .any(|row| row.starts_with("src/user.py::") && row.contains("later_defined")),
        "fixture precondition: a cold build binds user.py to later_defined"
    );
    assert_eq!(
        graph(&root),
        cold.0,
        "the build after a daemon drain reused a stale resolution; build said:\n{edited}"
    );
    assert_eq!(dead(&root), cold.2);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cold_scratch);
}

fn binding_path(root: &std::path::Path) -> std::path::PathBuf {
    reuse_dir(root).join("generation.json")
}

/// A reuse cache whose binding is missing, unreadable, from another store, or
/// from another generation is not reused: every file is resolved and the graph
/// is a cold build's.
fn assert_unbound_cache_resolves_everything(label: &str, damage: impl FnOnce(&std::path::Path)) {
    let root = scratch(label);
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    assert!(binding_path(&root).is_file(), "the build wrote a binding");
    damage(&root);
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 21 of 21 files"),
        "{label}: an unbound cache resolves every file; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_cache_with_no_binding_resolves_every_file() {
    assert_unbound_cache_resolves_everything("no-binding", |root| {
        std::fs::remove_file(binding_path(root)).unwrap();
    });
}

#[test]
fn a_cache_with_a_corrupt_binding_resolves_every_file() {
    assert_unbound_cache_resolves_everything("corrupt-binding", |root| {
        std::fs::write(binding_path(root), b"{{").unwrap();
    });
}

#[test]
fn a_cache_written_for_another_creation_time_resolves_every_file() {
    assert_unbound_cache_resolves_everything("other-created-at", |root| {
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(binding_path(root)).unwrap()).unwrap();
        value["created_at_bits"] = serde_json::json!(1.0f64.to_bits());
        std::fs::write(binding_path(root), serde_json::to_vec(&value).unwrap()).unwrap();
    });
}

#[test]
fn a_cache_written_for_an_older_generation_resolves_every_file() {
    assert_unbound_cache_resolves_everything("older-generation", |root| {
        let mut value: serde_json::Value =
            serde_json::from_slice(&std::fs::read(binding_path(root)).unwrap()).unwrap();
        let id = value["generation_id"].as_u64().unwrap();
        value["generation_id"] = serde_json::json!(id + 1);
        std::fs::write(binding_path(root), serde_json::to_vec(&value).unwrap()).unwrap();
    });
}

/// A replaced store can reuse the old store's latest generation id. The binding
/// names the row by `(id, created_at)`, so the same id with another creation
/// time is not the generation the blobs were resolved for.
#[test]
fn a_store_whose_latest_generation_id_matches_but_created_at_differs_is_refused() {
    let root = scratch("replaced-store");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
    let changed = conn
        .execute(
            "UPDATE generations SET created_at = created_at + 1.0
              WHERE id = (SELECT max(id) FROM generations)",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(conn);
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 21 of 21 files"),
        "a binding for another row of the same id is refused; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// A creation time with 17 significant digits, as a nanosecond clock produces.
/// The binding compares exact bits, so a valid binding for such a row is
/// honoured however the decimal text would round-trip.
fn assert_exact_created_at_is_reused(label: &str, created_at: f64) {
    let root = scratch(label);
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
    let changed = conn
        .execute(
            "UPDATE generations SET created_at = ?1
              WHERE id = (SELECT max(id) FROM generations)",
            [created_at],
        )
        .unwrap();
    assert_eq!(changed, 1);
    drop(conn);
    // The binding the build writes for this row, by the same encoding.
    let id: i64 = rusqlite::Connection::open(db_path(&root))
        .unwrap()
        .query_row("SELECT max(id) FROM generations", [], |row| row.get(0))
        .unwrap();
    std::fs::write(
        binding_path(&root),
        serde_json::to_vec(&serde_json::json!({
            "generation_id": id,
            "created_at_bits": created_at.to_bits(),
            "created_at": created_at,
        }))
        .unwrap(),
    )
    .unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 1 of 21 files"),
        "{label}: a binding for exactly this creation time is reused; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_binding_for_a_seventeen_digit_creation_time_is_reused() {
    assert_exact_created_at_is_reused("created-at-17", 1795366155.1264899);
}

#[test]
fn a_binding_for_a_creation_time_a_decimal_round_trip_misreads_is_reused() {
    // 17 significant digits that serde_json's default parser reads back one ULP
    // away from the f64 it was written from (found by search, not by hand).
    assert_exact_created_at_is_reused("created-at-ulp", 1795366155.0000021);
}

/// A binding written before the exact-bits field existed names only
/// `created_at`. It is not trusted: the build says so and resolves every file.
#[test]
fn a_legacy_binding_with_only_created_at_resolves_every_file() {
    let root = scratch("legacy-binding");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(binding_path(&root)).unwrap()).unwrap();
    assert!(
        value["created_at"].is_number(),
        "the build wrote created_at"
    );
    value.as_object_mut().unwrap().remove("created_at_bits");
    std::fs::write(binding_path(&root), serde_json::to_vec(&value).unwrap()).unwrap();
    edit_last_module(&root);
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        edited.contains("Resolved 21 of 21 files"),
        "a binding without exact bits resolves every file; output was:\n{edited}"
    );
    assert!(
        edited.contains("names no creation time"),
        "the diagnostic names the missing field; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn incremental_ts_reexport_edit_matches_full_build() {
    let root = scratch("ts-reexport-edit");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.ts"), "export function target() { return 1; }\n").unwrap();
    std::fs::write(src.join("b.ts"), "export function target() { return 2; }\n").unwrap();
    std::fs::write(src.join("barrel.ts"), "export { target } from './a';\n").unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { target } from './barrel';\nexport function run() { return target(); }\n",
    )
    .unwrap();
    for i in 0..8 {
        std::fs::write(
            src.join(format!("filler_{i}.ts")),
            format!("export function filler_{i}() {{ return {i}; }}\n"),
        )
        .unwrap();
    }

    build_with(&root, &["--lsp"]);
    std::fs::write(src.join("barrel.ts"), "export { target } from './b';\n").unwrap();
    let edited = build_with(&root, &["--lsp"]);
    assert!(
        !edited.contains("Resolved 12 of 12 files"),
        "unrelated filler files should be reused from cache; output was:\n{edited}"
    );
    let edges = graph(&root);
    assert!(
        edges.iter().any(|e| e.contains("src/consumer.ts")
            && e.contains("src/b.ts")
            && e.contains("target")),
        "consumer.ts must now resolve target to src/b.ts; edges:\n{edges:#?}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn incremental_rust_impl_target_move_matches_full_build() {
    let root = scratch("rust-impl-move");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "pub mod types;\npub mod impls;\npub mod caller;\n",
    )
    .unwrap();
    std::fs::write(src.join("types.rs"), "pub struct Foo;\npub struct Bar;\n").unwrap();
    std::fs::write(
        src.join("impls.rs"),
        "use crate::types::{Foo, Bar};\nimpl Foo { pub fn work(&self) {} }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("caller.rs"),
        "use crate::types::{Foo, Bar};\npub fn use_foo(f: Foo) { f.work(); }\npub fn use_bar(b: Bar) { b.work(); }\n",
    )
    .unwrap();
    for i in 0..8 {
        std::fs::write(
            src.join(format!("filler_{i}.rs")),
            format!("pub fn filler_{i}() -> usize {{ {i} }}\n"),
        )
        .unwrap();
    }

    build_text(&root);
    std::fs::write(
        src.join("impls.rs"),
        "use crate::types::{Foo, Bar};\nimpl Bar { pub fn work(&self) {} }\n",
    )
    .unwrap();
    let edited = build_text(&root);
    assert!(
        !edited.contains("Resolved 12 of 12 files"),
        "unrelated filler files should be reused from cache; output was:\n{edited}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn incremental_return_type_edit_matches_full_build() {
    let root = scratch("return-type-edit");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("models.ts"),
        "export class Alpha { run() { return 1; } }\nexport class Beta { run() { return 2; } }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("factory.ts"),
        "import { Alpha, Beta } from './models';\nexport function make(): Alpha { return new Alpha(); }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("caller.ts"),
        "import { make } from './factory';\nexport function go() { const x = make(); return x.run(); }\n",
    )
    .unwrap();
    for i in 0..8 {
        std::fs::write(
            src.join(format!("filler_{i}.ts")),
            format!("export function filler_{i}() {{ return {i}; }}\n"),
        )
        .unwrap();
    }

    build_text(&root);
    std::fs::write(
        src.join("factory.ts"),
        "import { Alpha, Beta } from './models';\nexport function make(): Beta { return new Beta(); }\n",
    )
    .unwrap();
    let edited = build_text(&root);
    assert!(
        !edited.contains("Resolved 11 of 11 files"),
        "unrelated filler files should be reused from cache; output was:\n{edited}"
    );
    let edges = graph(&root);
    assert!(
        edges
            .iter()
            .any(|e| e.contains("src/caller.ts") && e.contains("Beta.run")),
        "caller.ts must now resolve x.run() to Beta.run; edges:\n{edges:#?}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn incremental_go_package_rename_matches_full_build() {
    let root = scratch("go-pkg-rename");
    let pkg = root.join("pkg");
    let cmd = root.join("cmd");
    let other = root.join("other");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::create_dir_all(&cmd).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.22\n").unwrap();
    std::fs::write(
        pkg.join("lib.go"),
        "package foo\n\nfunc Helper() int { return 1 }\n",
    )
    .unwrap();
    std::fs::write(
        pkg.join("peer.go"),
        "package foo\n\nfunc Use() int { return Helper() }\n",
    )
    .unwrap();
    std::fs::write(
        cmd.join("main.go"),
        "package main\n\nimport \"example.com/demo/pkg\"\n\nfunc main() { _ = foo.Helper() }\n",
    )
    .unwrap();
    for i in 0..8 {
        std::fs::write(
            other.join(format!("filler_{i}.go")),
            format!("package other\n\nfunc Filler{i}() int {{ return {i} }}\n"),
        )
        .unwrap();
    }

    build_text(&root);
    std::fs::write(
        pkg.join("lib.go"),
        "package bar\n\nfunc Helper() int { return 1 }\n",
    )
    .unwrap();
    build_text(&root);
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn old_zst_format_reuse_directory_is_removed_on_build() {
    let root = scratch("zst-to-zst2-cleanup");
    write_independent_tree(&root);
    let old_zst = devmap_extract::paths::state_dir(&root).join(format!(
        "resolution-reuse-{}-zst",
        devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH
    ));
    std::fs::create_dir_all(&old_zst).unwrap();
    std::fs::write(old_zst.join("stale.json.zst"), b"stale").unwrap();

    build_text(&root);
    assert!(
        !reuse_dir(&root).exists(),
        "standard non-LSP build must not create legacy reuse directory"
    );
    assert!(
        !old_zst.exists(),
        "prior zst format reuse directory must be removed by remove_old_reuse_epochs"
    );
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Semantic non-body edits must never leave stale reused edges, must keep
// incremental extraction, and a subsequent pure function-body edit must reuse
// the clean cache. (These came with the `affected_closure` non-body check; the
// build path now validates reuse by recorded resolver index reads instead, so
// only files that read a changed index bucket are resolved again and the
// "every file is resolved" counts became "the result matches a cold build".)
// ---------------------------------------------------------------------------

fn build_json(root: &std::path::Path) -> serde_json::Value {
    let out = Command::new(devmap())
        .args(["--json", "build", "."])
        .current_dir(root)
        .output()
        .expect("devmap --json build");
    assert!(
        out.status.success(),
        "build --json failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("build --json emitted valid JSON")
}

/// Changing a TypeScript barrel re-export target alters `exports` without
/// changing any bare symbol name. The incremental build must re-resolve every
/// file (while still serving unchanged files from the extraction cache), match
/// a cold build, and persist fresh reuse blobs so a subsequent body-only edit
/// reuses the clean cache without inheriting stale edges.
#[test]
fn ts_barrel_reexport_change_reresolves_all_and_subsequent_body_edit_reuses_clean_cache() {
    let root = scratch("ts-barrel-reexport");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("a.ts"),
        "export function run(): number { return 1; }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("b.ts"),
        "export function run(): number { return 2; }\n",
    )
    .unwrap();
    std::fs::write(src.join("barrel.ts"), "export { run } from './a';\n").unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { run } from './barrel';\nexport function main(): number { return run(); }\n",
    )
    .unwrap();
    for i in 0..10 {
        std::fs::write(
            src.join(format!("filler_{i}.ts")),
            format!(
                "export function first_{i}(): number {{ return {i}; }}\n\
                 export function second_{i}(): number {{ return first_{i}(); }}\n"
            ),
        )
        .unwrap();
    }

    build(&root);
    let before_edges = graph(&root);
    assert!(
        before_edges
            .iter()
            .any(|row| row.contains("src/consumer.ts::main") && row.contains("src/a.ts::run")),
        "fixture precondition: consumer initially binds to a.ts::run: {before_edges:?}"
    );

    // Retarget barrel re-export from ./a to ./b (zero symbols in barrel.ts).
    std::fs::write(src.join("barrel.ts"), "export { run } from './b';\n").unwrap();
    let semantic = build_json(&root);
    assert!(
        semantic["files_resolved"]
            .as_u64()
            .is_some_and(|n| (2..=14).contains(&n)),
        "re-export change must re-resolve at least the barrel and its consumer: {semantic}"
    );
    assert_eq!(
        semantic["file_progress"]["extraction"]["cache_hits"].as_u64(),
        Some(13),
        "unchanged files must remain served from the extraction cache: {semantic}"
    );
    let after_edges = graph(&root);
    assert!(
        after_edges
            .iter()
            .any(|row| row.contains("src/consumer.ts::main") && row.contains("src/b.ts::run")),
        "consumer must now bind to b.ts::run: {after_edges:?}"
    );
    assert!(
        !after_edges
            .iter()
            .any(|row| row.contains("src/consumer.ts::main") && row.contains("src/a.ts::run")),
        "stale edge to a.ts::run must not survive: {after_edges:?}"
    );

    // Subsequent pure function-body edit (including extra lines that shift the
    // byte offsets of `second_0` below it) must reuse cached blobs for all
    // unmodified files and must not resurrect the stale edge.
    std::fs::write(
        src.join("filler_0.ts"),
        "export function first_0(): number {\n  const x = 1 + 2;\n  return x;\n}\n\
         export function second_0(): number { return first_0(); }\n",
    )
    .unwrap();
    let body_only = build_text(&root);
    assert!(
        body_only.contains("Resolved 1 of 14 files"),
        "pure TS function-body edit must reuse cached blobs for unmodified files; output was:\n{body_only}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// Moving a Rust `impl` block to a different target type keeps the same bare
/// method name (`work`) while changing `rust_scope_facts.method_impls` and
/// `symbols.parent_symbol`/`qualified_name`. Incremental build must re-resolve
/// all files and match cold, and a later pure body edit must reuse the cache.
#[test]
fn rust_impl_target_move_reresolves_all_and_body_edit_reuses_cache() {
    let root = scratch("rust-impl-move-reresolve");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("lib.rs"),
        "pub mod types;\npub mod impls;\npub mod caller;\n",
    )
    .unwrap();
    std::fs::write(src.join("types.rs"), "pub struct Foo;\npub struct Bar;\n").unwrap();
    std::fs::write(
        src.join("impls.rs"),
        "use crate::types::{Foo, Bar};\nimpl Foo {\n    pub fn work(&self) -> i32 { 1 }\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("caller.rs"),
        "use crate::types::{Foo, Bar};\n\
         pub fn use_foo(f: &Foo) -> i32 { f.work() }\n\
         pub fn use_bar(b: &Bar) -> i32 { b.work() }\n",
    )
    .unwrap();
    for i in 0..10 {
        std::fs::write(
            src.join(format!("filler_{i}.rs")),
            format!(
                "pub fn helper_{i}() -> i32 {{ {i} }}\n\
                 pub fn entry_{i}() -> i32 {{ helper_{i}() }}\n"
            ),
        )
        .unwrap();
    }

    build(&root);

    // Move `impl Foo` -> `impl Bar` (bare method name `work` is unchanged).
    std::fs::write(
        src.join("impls.rs"),
        "use crate::types::{Foo, Bar};\nimpl Bar {\n    pub fn work(&self) -> i32 { 1 }\n}\n",
    )
    .unwrap();
    let moved = build_text(&root);
    assert!(
        moved.contains("of 14 files"),
        "moving a Rust impl target must re-resolve its dependents; output was:\n{moved}"
    );
    let cold_scratch = scratch("rust-impl-move-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &cold_scratch),
        "incremental build after Rust impl target move must match cold"
    );

    // Pure function-body edit in a Rust filler file (with extra lines shifting
    // the second function's byte span) must reuse cached blobs.
    std::fs::write(
        src.join("filler_0.rs"),
        "pub fn helper_0() -> i32 {\n    let v = 40 + 2;\n    v\n}\n\
         pub fn entry_0() -> i32 { helper_0() }\n",
    )
    .unwrap();
    let body_only = build_text(&root);
    assert!(
        body_only.contains("Resolved 1 of 14 files"),
        "pure Rust function-body edit must reuse cached blobs; output was:\n{body_only}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cold_scratch);
}

/// Changing a factory function's return type keeps the same bare symbol name
/// (`make`) while changing `ExtractedSymbol::return_type`. Incremental build
/// must re-resolve all files so callers re-bind receiver method calls to the
/// new return type.
#[test]
fn return_type_change_reresolves_all_and_matches_cold() {
    let root = scratch("return-type-change");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("models.ts"),
        "export class Alpha { act(): number { return 1; } }\n\
         export class Beta { act(): number { return 2; } }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("factory.ts"),
        "import { Alpha, Beta } from './models';\n\
         export function make(): Alpha { return new Alpha(); }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("caller.ts"),
        "import { make } from './factory';\n\
         export function run(): number { const x = make(); return x.act(); }\n",
    )
    .unwrap();
    for i in 0..10 {
        std::fs::write(
            src.join(format!("filler_{i}.ts")),
            format!("export function f_{i}(): number {{ return {i}; }}\n"),
        )
        .unwrap();
    }

    build(&root);
    let before_edges = graph(&root);
    assert!(
        before_edges
            .iter()
            .any(|row| row.contains("src/caller.ts::run") && row.contains("Alpha.act")),
        "fixture precondition: caller initially binds to Alpha.act: {before_edges:?}"
    );

    // Change return type of `make` from Alpha to Beta (bare name unchanged).
    std::fs::write(
        src.join("factory.ts"),
        "import { Alpha, Beta } from './models';\n\
         export function make(): Beta { return new Beta(); }\n",
    )
    .unwrap();
    let changed = build_text(&root);
    assert!(
        changed.contains("of 13 files"),
        "return type change must re-resolve its dependents; output was:\n{changed}"
    );
    let after_edges = graph(&root);
    assert!(
        after_edges
            .iter()
            .any(|row| row.contains("src/caller.ts::run") && row.contains("Beta.act")),
        "caller must now bind to Beta.act: {after_edges:?}"
    );
    assert!(
        !after_edges
            .iter()
            .any(|row| row.contains("src/caller.ts::run") && row.contains("Alpha.act")),
        "stale edge to Alpha.act must not survive: {after_edges:?}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

/// Renaming a Go `package` header keeps the same bare symbol names while
/// changing `Extraction::go_package`. Incremental build must re-resolve all
/// files and match cold, and a later pure Go function-body edit must still
/// reuse cached blobs.
#[test]
fn go_package_rename_reresolves_all_and_body_edit_reuses_cache() {
    let root = scratch("go-package-rename");
    let alpha = root.join("alpha");
    let filler = root.join("filler");
    std::fs::create_dir_all(&alpha).unwrap();
    std::fs::create_dir_all(&filler).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/demo\n\ngo 1.22\n").unwrap();
    std::fs::write(
        alpha.join("def.go"),
        "package alpha\n\nfunc Helper() int {\n\treturn 1\n}\n",
    )
    .unwrap();
    std::fs::write(
        alpha.join("use.go"),
        "package alpha\n\nfunc Use() int {\n\treturn Helper()\n}\n",
    )
    .unwrap();
    for i in 0..10 {
        std::fs::write(
            filler.join(format!("f_{i}.go")),
            format!(
                "package filler\n\nfunc First_{i}() int {{\n\treturn {i}\n}}\n\n\
                 func Second_{i}() int {{\n\treturn First_{i}()\n}}\n"
            ),
        )
        .unwrap();
    }

    build(&root);
    let before_edges = graph(&root);
    assert!(
        before_edges
            .iter()
            .any(|row| row.contains("alpha/use.go::Use") && row.contains("alpha/def.go::Helper")),
        "fixture precondition: alpha/use.go::Use initially calls alpha/def.go::Helper: {before_edges:?}"
    );

    // Rename Go package in alpha/def.go without changing symbol name `Helper`.
    std::fs::write(
        alpha.join("def.go"),
        "package beta\n\nfunc Helper() int {\n\treturn 1\n}\n",
    )
    .unwrap();
    let renamed = build_text(&root);
    assert!(
        renamed.contains("of 13 files"),
        "Go package rename must re-resolve its dependents; output was:\n{renamed}"
    );
    let cold_scratch = scratch("go-package-rename-cold");
    assert_eq!(
        generation(&root),
        cold_generation(&root, &cold_scratch),
        "incremental build after Go package rename must match cold"
    );

    // Pure Go function-body edit (adding lines that shift `Second_0` span) must
    // reuse cached blobs for all unmodified files when per-file reuse is active.
    build_with(&root, &["--lsp"]);
    std::fs::write(
        filler.join("f_0.go"),
        "package filler\n\nfunc First_0() int {\n\tx := 1 + 2\n\treturn x\n}\n\n\
         func Second_0() int {\n\treturn First_0()\n}\n",
    )
    .unwrap();
    let body_only = build_with(&root, &["--lsp"]);
    assert!(
        body_only.contains("Resolved 1 of 13 files"),
        "pure Go function-body edit must reuse cached blobs; output was:\n{body_only}"
    );
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cold_scratch);
}

/// A scoped write trusts the stored digests for every file it does not compare.
/// When they do not add up, the build must compare everything, not fail.
#[test]
fn digests_that_disagree_with_the_rows_are_rebuilt_not_refused() {
    let root = scratch("digest-disagreement");
    write_independent_tree(&root);
    build(&root);
    {
        let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
        let damaged = conn
            .execute(
                "UPDATE digest_rows SET edge_rows = edge_rows + 1
                  WHERE row_id = (SELECT MIN(row_id) FROM digest_rows WHERE valid_to IS NULL)",
                [],
            )
            .unwrap();
        assert_eq!(damaged, 1, "fixture precondition: a digest row was changed");
    }
    edit_last_module(&root);
    build(&root);
    assert_matches_cold(&root);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn incremental_carry_forward_matches_cold_across_all_query_operations() {
    fn build_json(
        root: &std::path::Path,
        db: &std::path::Path,
        extra: &[&str],
    ) -> serde_json::Value {
        let mut cmd = Command::new(devmap());
        cmd.arg("build")
            .arg(".")
            .arg("--db")
            .arg(db)
            .arg("--json")
            .arg("--progress")
            .arg("never");
        for arg in extra {
            cmd.arg(arg);
        }
        let out = cmd.current_dir(root).output().expect("devmap build --json");
        assert!(
            out.status.success(),
            "build failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("valid build json")
    }

    fn normalize_json(
        v: &mut serde_json::Value,
        replace_from: Option<&str>,
        replace_to: Option<&str>,
    ) {
        match v {
            serde_json::Value::Object(map) => {
                for (k, val) in map.iter_mut() {
                    if k == "generation" || k == "generation_id" {
                        *val = serde_json::json!(0);
                    } else {
                        normalize_json(val, replace_from, replace_to);
                    }
                }
            }
            serde_json::Value::Array(arr) => {
                for item in arr.iter_mut() {
                    normalize_json(item, replace_from, replace_to);
                }
            }
            serde_json::Value::String(s) => {
                if let (Some(from), Some(to)) = (replace_from, replace_to) {
                    if s.contains(from) {
                        *s = s.replace(from, to);
                    }
                }
            }
            _ => {}
        }
    }

    fn copy_sources(from: &std::path::Path, to: &std::path::Path) {
        let _ = std::fs::remove_dir_all(to);
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.') {
                continue;
            }
            let src_p = entry.path();
            let dst_p = to.join(&name);
            if src_p.is_dir() {
                copy_sources(&src_p, &dst_p);
            } else {
                std::fs::copy(&src_p, &dst_p).unwrap();
            }
        }
    }

    fn query_all_17(
        db: &std::path::Path,
        replace_from: Option<&str>,
        replace_to: Option<&str>,
    ) -> std::collections::BTreeMap<&'static str, serde_json::Value> {
        let store = devmap_store::Store::open(db).expect("open store");
        let engine = devmap_query::StoreQueryEngine::new(&store);
        let req = |q: &str| devmap_query::Request {
            query: q.to_string(),
            token_budget: 20_000,
            min_confidence: 0.0,
            max_depth: 3,
        };
        let mut results: std::collections::BTreeMap<&'static str, serde_json::Value> =
            std::collections::BTreeMap::new();
        results.insert(
            "search",
            serde_json::to_value(engine.search(req("caller")).expect("search")).unwrap(),
        );
        results.insert(
            "dependencies",
            serde_json::to_value(engine.dependencies(req("hub")).expect("dependencies")).unwrap(),
        );
        results.insert(
            "impact",
            serde_json::to_value(engine.impact(req("leaf_0")).expect("impact")).unwrap(),
        );
        results.insert(
            "impact_layered",
            serde_json::to_value(
                engine
                    .impact_layered(req("leaf_0"))
                    .expect("impact_layered"),
            )
            .unwrap(),
        );
        results.insert(
            "neighbors",
            serde_json::to_value(
                engine
                    .neighbors(&["hub".to_string(), "leaf_0".to_string()], 20_000, 0.0, 2)
                    .expect("neighbors"),
            )
            .unwrap(),
        );
        results.insert(
            "trace",
            serde_json::to_value(engine.trace(req("hub")).expect("trace")).unwrap(),
        );
        results.insert(
            "explore",
            serde_json::to_value(
                engine
                    .explore("caller_0", 10, 20_000, 0.0, 2)
                    .expect("explore"),
            )
            .unwrap(),
        );
        results.insert(
            "affected_tests",
            serde_json::to_value(
                engine
                    .affected_tests(&["leaf_0".to_string()], 20_000, 0.0, 3)
                    .expect("affected_tests"),
            )
            .unwrap(),
        );
        results.insert(
            "dead_symbols",
            serde_json::to_value(engine.dead_symbols(20_000).expect("dead_symbols")).unwrap(),
        );
        results.insert(
            "architecture",
            serde_json::to_value(
                engine
                    .architecture(&devmap_query::architecture::ArchitectureQuery {
                        subsystem: None,
                        layer: None,
                        depth: None,
                        budget: 20_000,
                    })
                    .expect("architecture"),
            )
            .unwrap(),
        );
        results.insert(
            "clones",
            serde_json::to_value(engine.clones(20_000, None, 1, None).expect("clones")).unwrap(),
        );
        results.insert(
            "bloat",
            serde_json::to_value(
                engine
                    .bloat(20_000, Some(1), Some(1), None, true)
                    .expect("bloat"),
            )
            .unwrap(),
        );
        results.insert(
            "graph_intel",
            serde_json::to_value(engine.graph_intel(20_000, None, None).expect("graph_intel"))
                .unwrap(),
        );
        results.insert(
            "diagnostics",
            serde_json::to_value(engine.diagnostics(20_000, &[], false).expect("diagnostics"))
                .unwrap(),
        );
        results.insert(
            "skeleton",
            serde_json::to_value(engine.skeleton("src/hub.py", 20_000).expect("skeleton")).unwrap(),
        );
        results.insert(
            "package_manifests",
            serde_json::to_value(engine.package_manifests().expect("package_manifests")).unwrap(),
        );
        results.insert(
            "symbol_accesses",
            serde_json::to_value(
                engine
                    .symbol_accesses(
                        "hub",
                        devmap_query::access::AccessQueryOptions {
                            min_confidence: 0.0,
                            max_hydrated_files: 32,
                            mode_filter: None,
                        },
                    )
                    .expect("symbol_accesses"),
            )
            .unwrap(),
        );
        for val in results.values_mut() {
            normalize_json(val, replace_from, replace_to);
        }
        results
    }

    let root = scratch("carry-forward-17-ops");
    let cold1_root = scratch("carry-forward-17-ops-cold1");
    let src = root.join("src");
    let tests = root.join("tests");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tests).unwrap();
    std::fs::write(
        root.join("package.json"),
        r#"{"name":"demo-pkg","version":"1.0.0","dependencies":{}}"#,
    )
    .unwrap();
    for i in 0..12 {
        std::fs::write(
            src.join(format!("mod_{i}.py")),
            format!(
                "def leaf_{i}(x):\n    y = x + {i}\n    return y * 2\n\n\
                 def caller_{i}(x):\n    return leaf_{i}(x)\n\n\
                 def unused_{i}():\n    return {i}\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        src.join("hub.py"),
        "from mod_0 import caller_0\nfrom mod_1 import caller_1\n\n\
         def hub(x):\n    return caller_0(x) + caller_1(x)\n\n\
         def main():\n    return hub(1)\n\n\
         if __name__ == \"__main__\":\n    main()\n",
    )
    .unwrap();
    std::fs::write(
        tests.join("test_hub.py"),
        "from hub import hub\n\n\
         def test_hub_runs():\n    assert hub(1) >= 0\n",
    )
    .unwrap();

    let inc_db = root.join(".inc.sqlite");
    let root_canon = root.canonicalize().unwrap().to_string_lossy().into_owned();

    // 1. Cold build: fast path must NOT trigger.
    let cold0 = build_json(&root, &inc_db, &["--full"]);
    let fp0 = &cold0["persist_fast_path"];
    assert_eq!(
        fp0["scoped_digests"],
        serde_json::json!(false),
        "cold build must not scope digests: {fp0}"
    );
    assert_eq!(
        fp0["edge_snapshot_patched"],
        serde_json::json!(false),
        "cold build must not patch edge snapshot: {fp0}"
    );

    // 2. inc1: trailing comment edit on mod_10.py (edges, spans, and evidence bytes unchanged -> full carry-forward).
    std::fs::write(
        src.join("mod_10.py"),
        "def leaf_10(x):\n    y = x + 10\n    return y * 2\n\n\
         def caller_10(x):\n    return leaf_10(x)\n\n\
         def unused_10():\n    return 10\n\n\
         # trailing comment change\n",
    )
    .unwrap();
    let inc1 = build_json(&root, &inc_db, &[]);
    let fp1 = &inc1["persist_fast_path"];
    assert_eq!(
        fp1["scoped_digests"],
        serde_json::json!(true),
        "inc1 must take scoped digest fast path: {fp1}"
    );
    assert_eq!(
        fp1["edge_snapshot_patched"],
        serde_json::json!(true),
        "inc1 must reuse/patch edge snapshot: {fp1}"
    );
    assert_eq!(
        fp1["dead_symbols_carried"],
        serde_json::json!(true),
        "inc1 must carry dead symbols: {fp1}"
    );
    assert_eq!(
        fp1["architecture_carried"],
        serde_json::json!(true),
        "inc1 must carry architecture: {fp1}"
    );
    assert_eq!(
        fp1["summary_snapshot_carried"],
        serde_json::json!(true),
        "inc1 must carry summary snapshot: {fp1}"
    );
    assert_eq!(
        fp1["intel_carried"],
        serde_json::json!(true),
        "inc1 must carry graph intel: {fp1}"
    );
    assert_eq!(
        fp1["packages_carried"],
        serde_json::json!(true),
        "inc1 must carry packages: {fp1}"
    );

    // Verify all 17 devmap-query operations match a clean cold build on the same tree.
    copy_sources(&root, &cold1_root);
    let cold_db_1 = cold1_root.join(".cold1.sqlite");
    let _ = build_json(&cold1_root, &cold_db_1, &["--full"]);
    let cold1_canon = cold1_root
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let inc1_q = query_all_17(&inc_db, None, None);
    let cold1_q = query_all_17(&cold_db_1, Some(&cold1_canon), Some(&root_canon));
    for (op, inc_val) in &inc1_q {
        assert_eq!(
            inc_val, &cold1_q[op],
            "inc1 (full carry-forward) disagreed with cold --full on query operation `{op}`"
        );
    }

    // Helper to compare all 17 devmap-query operations against an isolated cold `--full` build.
    let assert_all_17_match_cold = |label: &str| {
        let cold_root = scratch(&format!("carry-forward-17-ops-{label}"));
        copy_sources(&root, &cold_root);
        let cold_db = cold_root.join(format!(".{label}.sqlite"));
        let _ = build_json(&cold_root, &cold_db, &["--full"]);
        let cold_canon = cold_root
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let inc_q = query_all_17(&inc_db, None, None);
        let cold_q = query_all_17(&cold_db, Some(&cold_canon), Some(&root_canon));
        for (op, inc_val) in &inc_q {
            assert_eq!(
                inc_val, &cold_q[op],
                "{label} disagreed with cold --full on query operation `{op}`"
            );
        }
        let _ = std::fs::remove_dir_all(&cold_root);
        inc_q
    };

    // Helper to check whether a symbol name appears in the `dead_symbols` JSON output.
    let dead_contains = |q: &std::collections::BTreeMap<&'static str, serde_json::Value>,
                         file: &str,
                         sym: &str|
     -> bool {
        q["dead_symbols"]["items"].as_array().is_some_and(|arr| {
            arr.iter()
                .any(|entry| entry["file_path"] == file && entry["symbol_name"] == sym)
        })
    };

    // 3. inc2: edge-modifying edit on mod_11.py (adds a cross-file call -> delta edge snapshot patch).
    std::fs::write(
        src.join("mod_11.py"),
        "from mod_0 import leaf_0\n\n\
         def leaf_11(x):\n    y = x + 11\n    return y * 2\n\n\
         def caller_11(x):\n    return leaf_11(x) + leaf_0(x)\n\n\
         def unused_11():\n    return 11\n",
    )
    .unwrap();
    let inc2 = build_json(&root, &inc_db, &[]);
    let fp2 = &inc2["persist_fast_path"];
    assert_eq!(
        fp2["scoped_digests"],
        serde_json::json!(true),
        "inc2 must take scoped digest fast path: {fp2}"
    );
    assert_eq!(
        fp2["edge_snapshot_patched"],
        serde_json::json!(true),
        "inc2 must patch edge snapshot incrementally: {fp2}"
    );
    assert_eq!(
        fp2["packages_carried"],
        serde_json::json!(true),
        "inc2 must carry packages: {fp2}"
    );

    // Verify all 17 devmap-query operations match a clean cold build on the inc2 tree.
    let inc2_q = assert_all_17_match_cold("inc2");
    assert!(
        dead_contains(&inc2_q, "src/mod_2.py", "unused_2"),
        "precondition: src/mod_2.py::unused_2 must start dead before inc3"
    );

    // 4. inc3: symbol in an UNCHANGED file (`src/mod_2.py::unused_2`) transitions dead -> alive
    //    when live caller `src/mod_1.py::caller_1` (called by `hub.py`) starts calling it.
    std::fs::write(
        src.join("mod_1.py"),
        "from mod_2 import unused_2\n\n\
         def leaf_1(x):\n    y = x + 1\n    return y * 2\n\n\
         def caller_1(x):\n    return leaf_1(x) + unused_2()\n\n\
         def unused_1():\n    return 1\n",
    )
    .unwrap();
    let inc3 = build_json(&root, &inc_db, &[]);
    let fp3 = &inc3["persist_fast_path"];
    assert_eq!(
        fp3["scoped_digests"],
        serde_json::json!(true),
        "inc3 (dead->alive in unchanged file) must take scoped digest fast path: {fp3}"
    );
    assert_eq!(
        fp3["edge_snapshot_patched"],
        serde_json::json!(true),
        "inc3 (dead->alive in unchanged file) must patch edge snapshot: {fp3}"
    );
    assert_eq!(
        fp3["dead_symbols_carried"],
        serde_json::json!(false),
        "inc3 must NOT carry dead symbols when edges changed: {fp3}"
    );
    let inc3_q = assert_all_17_match_cold("inc3-dead-to-alive");
    assert!(
        !dead_contains(&inc3_q, "src/mod_2.py", "unused_2"),
        "src/mod_2.py::unused_2 (unchanged file) must become alive in inc3"
    );

    // 5. inc4: symbol in the same UNCHANGED file (`src/mod_2.py::unused_2`) transitions alive -> dead
    //    when `src/mod_1.py::caller_1` removes the call.
    std::fs::write(
        src.join("mod_1.py"),
        "def leaf_1(x):\n    y = x + 1\n    return y * 2\n\n\
         def caller_1(x):\n    return leaf_1(x)\n\n\
         def unused_1():\n    return 1\n",
    )
    .unwrap();
    let inc4 = build_json(&root, &inc_db, &[]);
    let fp4 = &inc4["persist_fast_path"];
    assert_eq!(
        fp4["scoped_digests"],
        serde_json::json!(true),
        "inc4 (alive->dead in unchanged file) must take scoped digest fast path: {fp4}"
    );
    assert_eq!(
        fp4["edge_snapshot_patched"],
        serde_json::json!(true),
        "inc4 (alive->dead in unchanged file) must patch edge snapshot: {fp4}"
    );
    assert_eq!(
        fp4["dead_symbols_carried"],
        serde_json::json!(false),
        "inc4 must NOT carry dead symbols when edges changed: {fp4}"
    );
    let inc4_q = assert_all_17_match_cold("inc4-alive-to-dead");
    assert!(
        dead_contains(&inc4_q, "src/mod_2.py", "unused_2"),
        "src/mod_2.py::unused_2 (unchanged file) must return to dead in inc4"
    );

    // 6. inc5: file added (`src/added_mod.py`) with cross-file call + new dead symbol.
    std::fs::write(
        src.join("added_mod.py"),
        "from mod_0 import leaf_0\n\n\
         def added_leaf(x):\n    return leaf_0(x) + 100\n\n\
         def added_unused():\n    return 999\n",
    )
    .unwrap();
    let inc5 = build_json(&root, &inc_db, &[]);
    let fp5 = &inc5["persist_fast_path"];
    assert_eq!(
        fp5["dead_symbols_carried"],
        serde_json::json!(false),
        "inc5 (file added) must not carry dead symbols: {fp5}"
    );
    assert_eq!(
        fp5["architecture_carried"],
        serde_json::json!(false),
        "inc5 (file added) must not carry architecture: {fp5}"
    );
    assert_eq!(
        fp5["summary_snapshot_carried"],
        serde_json::json!(false),
        "inc5 (file added) must not carry summary snapshot: {fp5}"
    );
    assert_eq!(
        fp5["intel_carried"],
        serde_json::json!(false),
        "inc5 (file added) must not carry graph intel: {fp5}"
    );
    assert_eq!(
        fp5["packages_carried"],
        serde_json::json!(false),
        "inc5 (file added -> full_rewrite) must not carry packages: {fp5}"
    );
    let inc5_q = assert_all_17_match_cold("inc5-file-added");
    assert!(
        dead_contains(&inc5_q, "src/added_mod.py", "added_unused"),
        "newly added file's dead symbol must appear in dead_symbols"
    );

    // 7. inc6: follow-up comment edit on the newly added file must resume full carry-forward.
    std::fs::write(
        src.join("added_mod.py"),
        "from mod_0 import leaf_0\n\n\
         def added_leaf(x):\n    return leaf_0(x) + 100\n\n\
         def added_unused():\n    return 999\n\n\
         # comment edit on added file\n",
    )
    .unwrap();
    let inc6 = build_json(&root, &inc_db, &[]);
    let fp6 = &inc6["persist_fast_path"];
    assert_eq!(
        fp6["scoped_digests"],
        serde_json::json!(true),
        "inc6 (follow-up after add) must resume scoped digests: {fp6}"
    );
    assert_eq!(
        fp6["edge_snapshot_patched"],
        serde_json::json!(true),
        "inc6 (follow-up after add) must resume edge snapshot patching: {fp6}"
    );
    assert_eq!(
        fp6["dead_symbols_carried"],
        serde_json::json!(true),
        "inc6 (follow-up after add) must resume dead symbol carry-forward: {fp6}"
    );
    assert_all_17_match_cold("inc6-after-add");

    // 8. inc7: file deleted (`src/added_mod.py` and `src/mod_8.py`).
    std::fs::remove_file(src.join("added_mod.py")).unwrap();
    std::fs::remove_file(src.join("mod_8.py")).unwrap();
    let inc7 = build_json(&root, &inc_db, &[]);
    let fp7 = &inc7["persist_fast_path"];
    assert_eq!(
        fp7["dead_symbols_carried"],
        serde_json::json!(false),
        "inc7 (file deleted) must not carry dead symbols: {fp7}"
    );
    assert_eq!(
        fp7["architecture_carried"],
        serde_json::json!(false),
        "inc7 (file deleted) must not carry architecture: {fp7}"
    );
    assert_eq!(
        fp7["summary_snapshot_carried"],
        serde_json::json!(false),
        "inc7 (file deleted) must not carry summary snapshot: {fp7}"
    );
    assert_eq!(
        fp7["intel_carried"],
        serde_json::json!(false),
        "inc7 (file deleted) must not carry graph intel: {fp7}"
    );
    assert_eq!(
        fp7["packages_carried"],
        serde_json::json!(false),
        "inc7 (file deleted -> full_rewrite) must not carry packages: {fp7}"
    );
    let inc7_q = assert_all_17_match_cold("inc7-file-deleted");
    assert!(
        !dead_contains(&inc7_q, "src/added_mod.py", "added_unused"),
        "deleted file src/added_mod.py must be absent from dead_symbols"
    );
    assert!(
        !dead_contains(&inc7_q, "src/mod_8.py", "unused_8"),
        "deleted file src/mod_8.py must be absent from dead_symbols"
    );

    // 8b. inc7b: explicit `--deleted` removal of `src/mod_6.py` (exercises non-empty `deleted_paths`
    //     with `scope_by_digest = true` and `patch_files` `deleted_refs`).
    std::fs::remove_file(src.join("mod_6.py")).unwrap();
    let inc7b = build_json(&root, &inc_db, &["--deleted", "src/mod_6.py"]);
    let fp7b = &inc7b["persist_fast_path"];
    assert_eq!(
        fp7b["dead_symbols_carried"],
        serde_json::json!(false),
        "inc7b (--deleted) must not carry dead symbols: {fp7b}"
    );
    assert_eq!(
        fp7b["architecture_carried"],
        serde_json::json!(false),
        "inc7b (--deleted) must not carry architecture: {fp7b}"
    );
    assert_eq!(
        fp7b["summary_snapshot_carried"],
        serde_json::json!(false),
        "inc7b (--deleted) must not carry summary snapshot: {fp7b}"
    );
    assert_eq!(
        fp7b["intel_carried"],
        serde_json::json!(false),
        "inc7b (--deleted) must not carry graph intel: {fp7b}"
    );
    let inc7b_q = assert_all_17_match_cold("inc7b-explicit-deleted");
    assert!(
        !dead_contains(&inc7b_q, "src/mod_6.py", "unused_6"),
        "explicitly deleted file src/mod_6.py must be absent from dead_symbols"
    );

    // 9. inc8: follow-up comment edit after deletion must resume full carry-forward cleanly.
    std::fs::write(
        src.join("mod_7.py"),
        "def leaf_7(x):\n    y = x + 7\n    return y * 2\n\n\
         def caller_7(x):\n    return leaf_7(x)\n\n\
         def unused_7():\n    return 7\n\n\
         # comment edit after deletion\n",
    )
    .unwrap();
    let inc8 = build_json(&root, &inc_db, &[]);
    let fp8 = &inc8["persist_fast_path"];
    assert_eq!(
        fp8["scoped_digests"],
        serde_json::json!(true),
        "inc8 (follow-up after delete) must resume scoped digests: {fp8}"
    );
    assert_eq!(
        fp8["edge_snapshot_patched"],
        serde_json::json!(true),
        "inc8 (follow-up after delete) must resume edge snapshot patching: {fp8}"
    );
    assert_eq!(
        fp8["dead_symbols_carried"],
        serde_json::json!(true),
        "inc8 (follow-up after delete) must resume dead symbol carry-forward: {fp8}"
    );
    assert_all_17_match_cold("inc8-after-delete");

    // 10. --verify-rows must force fallback to full-generation write.
    std::fs::write(
        src.join("mod_9.py"),
        "def leaf_9(x):\n    # verify fallback\n    y = x + 9\n    return y * 2\n\n\
         def caller_9(x):\n    return leaf_9(x)\n\n\
         def unused_9():\n    return 9\n",
    )
    .unwrap();
    let verified = build_json(&root, &inc_db, &["--verify-rows"]);
    let fp_v = &verified["persist_fast_path"];
    assert_eq!(
        fp_v["scoped_digests"],
        serde_json::json!(false),
        "--verify-rows must disable scoped digests: {fp_v}"
    );
    assert_eq!(
        fp_v["edge_snapshot_patched"],
        serde_json::json!(false),
        "--verify-rows must disable edge snapshot patching: {fp_v}"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&cold1_root);
}

#[test]
fn tampered_reuse_blob_disables_scoped_digests_even_when_mtime_predates_binding() {
    let root = scratch("tampered-blob-sha256-mtime-backdated");
    write_independent_tree(&root);
    build_with(&root, &["--lsp"]);

    // Record the original mtime of the blob before tampering.
    let blob = blob_for(&root, "src/mod_2.py");
    let orig_mtime = std::fs::metadata(&blob)
        .unwrap()
        .modified()
        .expect("blob mtime");

    // Tamper with an unchanged file's reuse blob (keeping edge count identical)
    // and backdate its mtime to predating/matching the binding mtime.
    let mut value = read_blob(&blob);
    let edge = value["edges"]
        .as_array_mut()
        .and_then(|edges| edges.iter_mut().find(|edge| edge["edge_kind"] == "Calls"))
        .expect("mod_2 holds a call edge");
    edge["target_symbol"] = serde_json::json!("src/mod_2.py::tampered_with_backdated_mtime");
    write_blob(&blob, &value);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&blob)
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();

    // Edit an unrelated module and run an incremental build.
    edit_last_module(&root);
    let out = Command::new(devmap())
        .args(["build", ".", "--json", "--lsp", "--progress", "never"])
        .current_dir(&root)
        .output()
        .expect("devmap build --json --lsp");
    assert!(
        out.status.success(),
        "devmap build --json --lsp failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("devmap build --json --lsp emitted valid JSON");
    assert_eq!(
        json["persist_fast_path"]["scoped_digests"],
        serde_json::json!(false),
        "SHA-256 mismatch against generation.json must disable scoped_digests even when mtime <= binding mtime: {}",
        json["persist_fast_path"]
    );
    assert!(
        graph(&root)
            .iter()
            .any(|row| row.contains("tampered_with_backdated_mtime")),
        "fallback to full digest comparison must pick up the modified edge from the reuse blob"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// End-to-end warm-daemon CLI build routing and full-query parity test:
/// starts a live `devmap serve` daemon, routes `cold`, `inc1`, and `inc2`
/// builds over IPC (`DEVMAP_IPC_PATH`), then compares all 17 `devmap-query`
/// `StoreQueryEngine` methods against a fresh cold `--full --no-daemon` build
/// on the exact same working tree.
#[cfg(unix)]
#[test]
fn warm_daemon_incremental_build_matches_cold_full_across_all_query_methods() {
    use devmap_query::{Request, StoreQueryEngine};
    use std::time::{Duration, Instant};

    let base = scratch("warm-daemon-17-queries");
    let root = base.join("repo");
    let src = root.join("src");
    let tests_dir = root.join("tests");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&tests_dir).unwrap();

    std::fs::write(
        root.join("pyproject.toml"),
        "[project]\nname = \"parity-demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(
        src.join("core.py"),
        "def compute(x):\n    return x + 1\n\n\ndef unused_core():\n    return 0\n",
    )
    .unwrap();
    std::fs::write(
        src.join("service.py"),
        "from core import compute\n\n\ndef run_service(v):\n    return compute(v) * 2\n",
    )
    .unwrap();
    std::fs::write(src.join("leaf_a.py"), "def alpha():\n    return 10\n").unwrap();
    std::fs::write(src.join("leaf_b.py"), "def beta():\n    return 20\n").unwrap();
    std::fs::write(
        tests_dir.join("test_service.py"),
        "from service import run_service\n\n\ndef test_run_service():\n    assert run_service(2) == 6\n",
    )
    .unwrap();

    let warm_db = base.join("warm.sqlite");
    let cold_db = base.join("cold.sqlite");
    let sock = base.join("warm.sock");

    // Start live `devmap serve --allow-ipc-build` bound to `warm_db` and `sock`.
    let mut daemon = Command::new(devmap())
        .args([
            "serve",
            root.to_str().unwrap(),
            "--db",
            warm_db.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
            "--allow-ipc-build",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn devmap serve");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear at {sock:?}");

    let run_warm_build = |extra: &[&str]| -> serde_json::Value {
        let mut cmd = Command::new(devmap());
        cmd.args([
            "build",
            root.to_str().unwrap(),
            "--db",
            warm_db.to_str().unwrap(),
            "--json",
            "--progress",
            "never",
        ]);
        cmd.args(extra);
        cmd.env("DEVMAP_IPC_PATH", &sock);
        // The default 12 ms probe reads a slow runner's live daemon as wedged.
        cmd.env("DEVMAP_DAEMON_PROBE_TIMEOUT_MS", "10000");
        let out = cmd.output().expect("warm devmap build");
        assert!(
            out.status.success(),
            "warm build failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).expect("parse warm build json")
    };

    // 1. Cold full build through daemon primes the warm cache.
    let b0 = run_warm_build(&["--full"]);
    assert_eq!(b0["warm_daemon"], serde_json::json!(true));

    // 2. inc1: local edit to leaf_a.py.
    std::fs::write(
        src.join("leaf_a.py"),
        "def alpha():\n    return 11\n# inc1 edit\n",
    )
    .unwrap();
    let b1 = run_warm_build(&[]);
    assert_eq!(b1["warm_daemon"], serde_json::json!(true));
    assert_eq!(b1["warm_cache_hit"], serde_json::json!(true));

    // 3. inc2: local edit to leaf_b.py (steady-state incremental analysis).
    std::fs::write(
        src.join("leaf_b.py"),
        "def beta():\n    return 22\n# inc2 edit\n",
    )
    .unwrap();
    let b2 = run_warm_build(&[]);
    assert_eq!(b2["warm_daemon"], serde_json::json!(true));
    assert_eq!(b2["warm_cache_hit"], serde_json::json!(true));
    assert_eq!(b2["incremental_analysis"], serde_json::json!(true));

    // Stop daemon cleanly.
    let _ = daemon.kill();
    let _ = daemon.wait();

    // 4. Fresh cold --full --no-daemon build of the exact same tree.
    let cold_out = Command::new(devmap())
        .args([
            "build",
            root.to_str().unwrap(),
            "--db",
            cold_db.to_str().unwrap(),
            "--full",
            "--no-daemon",
            "--json",
            "--progress",
            "never",
        ])
        .output()
        .expect("cold devmap build");
    assert!(
        cold_out.status.success(),
        "cold build failed: {}",
        String::from_utf8_lossy(&cold_out.stderr)
    );

    // 5. Compare all 17 devmap-query methods between warm_db and cold_db.
    let warm_store = devmap_store::Store::open_read_only(&warm_db).unwrap();
    let cold_store = devmap_store::Store::open_read_only(&cold_db).unwrap();
    let warm_q = StoreQueryEngine::new(&warm_store);
    let cold_q = StoreQueryEngine::new(&cold_store);

    fn normalize(mut v: serde_json::Value) -> serde_json::Value {
        fn strip(val: &mut serde_json::Value) {
            match val {
                serde_json::Value::Object(map) => {
                    map.remove("generation_id");
                    map.remove("built_at");
                    map.remove("build_ms");
                    for child in map.values_mut() {
                        strip(child);
                    }
                }
                serde_json::Value::Array(arr) => {
                    for child in arr.iter_mut() {
                        strip(child);
                    }
                }
                _ => {}
            }
        }
        strip(&mut v);
        v
    }

    let check = |name: &str, w: serde_json::Value, c: serde_json::Value| {
        assert_eq!(
            normalize(w),
            normalize(c),
            "warm daemon vs cold full parity mismatch on query method `{name}`"
        );
    };

    let req = |q: &str| Request {
        query: q.to_string(),
        token_budget: 2000,
        min_confidence: 0.0,
        max_depth: 3,
    };

    // 1. search
    check(
        "search",
        serde_json::to_value(warm_q.search(req("compute")).unwrap()).unwrap(),
        serde_json::to_value(cold_q.search(req("compute")).unwrap()).unwrap(),
    );
    // 2. dependencies
    check(
        "dependencies",
        serde_json::to_value(warm_q.dependencies(req("run_service")).unwrap()).unwrap(),
        serde_json::to_value(cold_q.dependencies(req("run_service")).unwrap()).unwrap(),
    );
    // 3. impact
    check(
        "impact",
        serde_json::to_value(warm_q.impact(req("compute")).unwrap()).unwrap(),
        serde_json::to_value(cold_q.impact(req("compute")).unwrap()).unwrap(),
    );
    // 4. impact_layered
    check(
        "impact_layered",
        serde_json::to_value(warm_q.impact_layered(req("compute")).unwrap()).unwrap(),
        serde_json::to_value(cold_q.impact_layered(req("compute")).unwrap()).unwrap(),
    );
    // 5. neighbors
    let targets = vec!["compute".to_string()];
    check(
        "neighbors",
        serde_json::to_value(warm_q.neighbors(&targets, 2000, 0.0, 2).unwrap()).unwrap(),
        serde_json::to_value(cold_q.neighbors(&targets, 2000, 0.0, 2).unwrap()).unwrap(),
    );
    // 6. trace
    check(
        "trace",
        serde_json::to_value(warm_q.trace(req("run_service -> compute")).unwrap()).unwrap(),
        serde_json::to_value(cold_q.trace(req("run_service -> compute")).unwrap()).unwrap(),
    );
    // 7. explore
    check(
        "explore",
        serde_json::to_value(warm_q.explore("compute", 10, 2000, 0.0, 2).unwrap()).unwrap(),
        serde_json::to_value(cold_q.explore("compute", 10, 2000, 0.0, 2).unwrap()).unwrap(),
    );
    // 8. affected_tests
    check(
        "affected_tests",
        serde_json::to_value(warm_q.affected_tests(&targets, 2000, 0.0, 4).unwrap()).unwrap(),
        serde_json::to_value(cold_q.affected_tests(&targets, 2000, 0.0, 4).unwrap()).unwrap(),
    );
    // 9. dead_symbols
    check(
        "dead_symbols",
        serde_json::to_value(warm_q.dead_symbols(2000).unwrap()).unwrap(),
        serde_json::to_value(cold_q.dead_symbols(2000).unwrap()).unwrap(),
    );
    // 10. architecture
    let arch_q = devmap_query::architecture::ArchitectureQuery::default();
    check(
        "architecture",
        serde_json::to_value(warm_q.architecture(&arch_q).unwrap()).unwrap(),
        serde_json::to_value(cold_q.architecture(&arch_q).unwrap()).unwrap(),
    );
    // 11. clones
    check(
        "clones",
        serde_json::to_value(warm_q.clones(2000, None, 1, None).unwrap()).unwrap(),
        serde_json::to_value(cold_q.clones(2000, None, 1, None).unwrap()).unwrap(),
    );
    // 12. bloat
    check(
        "bloat",
        serde_json::to_value(warm_q.bloat(2000, None, None, None, true).unwrap()).unwrap(),
        serde_json::to_value(cold_q.bloat(2000, None, None, None, true).unwrap()).unwrap(),
    );
    // 13. graph_intel
    check(
        "graph_intel",
        serde_json::to_value(warm_q.graph_intel(2000, None, None).unwrap()).unwrap(),
        serde_json::to_value(cold_q.graph_intel(2000, None, None).unwrap()).unwrap(),
    );
    // 14. diagnostics
    check(
        "diagnostics",
        serde_json::to_value(warm_q.diagnostics(2000, &[], false).unwrap()).unwrap(),
        serde_json::to_value(cold_q.diagnostics(2000, &[], false).unwrap()).unwrap(),
    );
    // 15. skeleton
    check(
        "skeleton",
        serde_json::to_value(warm_q.skeleton("src/core.py", 2000).unwrap()).unwrap(),
        serde_json::to_value(cold_q.skeleton("src/core.py", 2000).unwrap()).unwrap(),
    );
    // 16. package_manifests
    check(
        "package_manifests",
        serde_json::to_value(warm_q.package_manifests().unwrap()).unwrap(),
        serde_json::to_value(cold_q.package_manifests().unwrap()).unwrap(),
    );
    // 17. symbol_accesses
    let acc_opts = devmap_query::access::AccessQueryOptions::default();
    check(
        "symbol_accesses",
        serde_json::to_value(
            warm_q
                .symbol_accesses("run_service", acc_opts.clone())
                .unwrap(),
        )
        .unwrap(),
        serde_json::to_value(cold_q.symbol_accesses("run_service", acc_opts).unwrap()).unwrap(),
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Security regression test: a default `devmap serve` (without `--allow-ipc-build`)
/// must reject `IpcCommand::Build` on the socket with `build_disabled`, report
/// `ipc_build_enabled: false` in `handshake`, and cause `devmap build` to fall
/// back cleanly to local execution instead of triggering a daemon-side write.
#[cfg(unix)]
#[test]
fn default_daemon_rejects_ipc_build_and_cli_falls_back_locally() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    let base = scratch("no-ipc-build");
    let root = base.join("repo");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("mod.py"), "def hello():\n    return 1\n").unwrap();

    let db = base.join("store.sqlite");
    let sock = base.join("default.sock");

    // Start default `devmap serve` (no `--allow-ipc-build`).
    let mut daemon = Command::new(devmap())
        .args([
            "serve",
            root.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--socket",
            sock.to_str().unwrap(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn default devmap serve");

    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(sock.exists(), "daemon socket did not appear at {sock:?}");

    let send_raw = |payload: serde_json::Value| -> serde_json::Value {
        let mut stream = UnixStream::connect(&sock).expect("connect to daemon socket");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut bytes = serde_json::to_vec(&payload).unwrap();
        bytes.push(b'\n');
        stream.write_all(&bytes).unwrap();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).expect("parse daemon json reply")
    };

    // 1. Handshake reports `ipc_build_enabled: false` and a non-null `store_path`.
    let hs = send_raw(serde_json::json!({
        "version": 1,
        "cmd": "handshake",
    }));
    assert_eq!(hs["ok"], serde_json::json!(true), "handshake reply: {hs}");
    assert_eq!(
        hs["result"]["ipc_build_enabled"],
        serde_json::json!(false),
        "default daemon must report ipc_build_enabled=false: {hs}"
    );
    assert!(
        hs["result"]["store_path"].is_string(),
        "default daemon must report non-null store_path: {hs}"
    );

    // 2. Direct `IpcCommand::Build` on the socket is rejected with `build_disabled`.
    let build_reply = send_raw(serde_json::json!({
        "version": 1,
        "cmd": "build",
        "full": false,
    }));
    assert_eq!(
        build_reply["ok"],
        serde_json::json!(false),
        "default daemon must reject IpcCommand::Build: {build_reply}"
    );
    assert_eq!(
        build_reply["error"]["code"],
        serde_json::json!("build_disabled"),
        "expected build_disabled error code: {build_reply}"
    );

    // 3. `devmap build` with `DEVMAP_IPC_PATH` pointing to the default daemon
    //    falls back locally instead of executing inside the daemon.
    let out = Command::new(devmap())
        .args([
            "build",
            root.to_str().unwrap(),
            "--db",
            db.to_str().unwrap(),
            "--json",
            "--progress",
            "never",
        ])
        .env("DEVMAP_IPC_PATH", &sock)
        .env("DEVMAP_DAEMON_PROBE_TIMEOUT_MS", "10000")
        .output()
        .expect("run devmap build");
    assert!(
        out.status.success(),
        "local fallback build failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse fallback build json");
    assert_ne!(
        parsed.get("warm_daemon"),
        Some(&serde_json::json!(true)),
        "build must not route through a default daemon without --allow-ipc-build: {parsed}"
    );

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = std::fs::remove_dir_all(&base);
}

fn unresolved_rows(root: &std::path::Path) -> Vec<String> {
    let store = devmap_store::Store::open(db_path(root)).unwrap();
    let mut rows: Vec<String> = store
        .latest_unresolved(10_000)
        .unwrap()
        .into_iter()
        .map(|(file, sym, target)| format!("{file}::{sym} -> {target}"))
        .collect();
    rows.sort();
    rows
}

fn node_rows(root: &std::path::Path) -> Vec<String> {
    let store = devmap_store::Store::open(db_path(root)).unwrap();
    let mut rows: Vec<String> = store
        .latest_extractions()
        .unwrap()
        .into_iter()
        .flat_map(|ext| {
            let path = ext.file_path;
            ext.symbols.into_iter().map(move |sym| {
                format!(
                    "{}::{} [{:?}] {}-{}",
                    path, sym.name, sym.kind, sym.span.start_byte, sym.span.end_byte
                )
            })
        })
        .collect();
    rows.sort();
    rows
}

fn run_query_json(root: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let mut cmd = Command::new(devmap());
    cmd.arg("--json").args(args).current_dir(root);
    let out = cmd.output().expect("devmap query");
    assert!(
        out.status.success(),
        "devmap {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    let mut val: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("devmap query emitted valid JSON");
    // Strip path/generation envelope fields that differ between two scratch roots.
    if let Some(obj) = val.as_object_mut() {
        obj.remove("repository");
        obj.remove("source_freshness");
        obj.remove("repo_root");
        obj.remove("db_path");
        obj.remove("generation");
        obj.remove("generation_id");
        if let Some(un) = obj
            .get_mut("unresolved_namesakes")
            .and_then(|v| v.as_object_mut())
        {
            un.remove("generation_id");
        }
    }
    val
}

fn assert_full_build_and_query_parity_with_cold(inc_root: &std::path::Path, label: &str) {
    let cold_root = scratch(&format!("{label}-cold"));
    let _ = std::fs::remove_dir_all(&cold_root);
    copy_tree(inc_root, &cold_root);
    let cold_out = build_json(&cold_root);
    assert_eq!(
        cold_out["delta_index_used"].as_bool(),
        Some(false),
        "{label}: cold build must not use delta sidecars"
    );

    assert_eq!(
        node_rows(inc_root),
        node_rows(&cold_root),
        "{label}: nodes mismatch between delta-incremental and cold build"
    );
    assert_eq!(
        graph(inc_root),
        graph(&cold_root),
        "{label}: resolved edges mismatch between delta-incremental and cold build"
    );
    assert_eq!(
        unresolved_rows(inc_root),
        unresolved_rows(&cold_root),
        "{label}: unresolved references mismatch between delta-incremental and cold build"
    );
    assert_eq!(
        analysis(inc_root),
        analysis(&cold_root),
        "{label}: analysis summary mismatch between delta-incremental and cold build"
    );
    assert_eq!(
        dead(inc_root),
        dead(&cold_root),
        "{label}: dead symbols mismatch between delta-incremental and cold build"
    );

    // Compare real CLI query surfaces end-to-end.
    for query_args in [
        &["search", "compute"][..],
        &["deps", "src/consumer.ts"][..],
        &["impact", "compute"][..],
        &["dead"][..],
    ] {
        assert_eq!(
            run_query_json(inc_root, query_args),
            run_query_json(&cold_root, query_args),
            "{label}: CLI query {:?} diverged between delta-incremental and cold build",
            query_args
        );
    }

    let _ = std::fs::remove_dir_all(&cold_root);
}

/// End-to-end build-level parity test proving that incremental `devmap build`
/// runs which actually read the persisted delta sidecars (`delta_index_used: true`)
/// across TypeScript, Rust, Go, and Python edits (both body-local and
/// symbol/call-mutating edits, chained across `inc1` -> `inc2`) produce the
/// exact same store tables and CLI query answers as a fresh cold rebuild.
#[test]
fn persisted_delta_sidecars_multi_language_incremental_build_matches_cold_rebuild() {
    let root = scratch("delta-sidecar-parity");
    let src = root.join("src");
    let pkg = root.join("pkg");
    let cmd = root.join("cmd");
    let py = root.join("py");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::create_dir_all(&cmd).unwrap();
    std::fs::create_dir_all(&py).unwrap();

    // TypeScript files
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 1; }\n\
         export function auxiliary(x: number): number { return x * 2; }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { compute, auxiliary } from './math';\n\
         export function runTs(n: number): number { return compute(n); }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("filler.ts"),
        "export function fillerTs(): number { return 42; }\n",
    )
    .unwrap();

    // Rust files
    std::fs::write(src.join("lib.rs"), "pub mod helper;\npub mod caller;\n").unwrap();
    std::fs::write(
        src.join("helper.rs"),
        "pub fn rs_compute(v: i32) -> i32 { v + 1 }\n\
         pub fn rs_extra(v: i32) -> i32 { v * 3 }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("caller.rs"),
        "use crate::helper::{rs_compute, rs_extra};\n\
         pub fn run_rs(v: i32) -> i32 { rs_compute(v) }\n",
    )
    .unwrap();

    // Go files
    std::fs::write(
        root.join("go.mod"),
        "module example.com/parity\n\ngo 1.22\n",
    )
    .unwrap();
    std::fs::write(
        pkg.join("calc.go"),
        "package pkg\n\nfunc Compute(x int) int { return x + 1 }\nfunc Extra(x int) int { return x * 2 }\n",
    )
    .unwrap();
    std::fs::write(
        cmd.join("main.go"),
        "package main\n\nimport \"example.com/parity/pkg\"\n\nfunc main() { _ = pkg.Compute(5) }\n",
    )
    .unwrap();

    // Python files
    std::fs::write(
        py.join("calc.py"),
        "def py_compute(x):\n    return x + 1\n\ndef py_extra(x):\n    return x * 2\n",
    )
    .unwrap();
    std::fs::write(
        py.join("app.py"),
        "from calc import py_compute, py_extra\n\ndef run_py(x):\n    return py_compute(x)\n",
    )
    .unwrap();

    // 1. Cold build populates SQLite delta reuse tables (`delta_resolution_meta`
    //    and `delta_file_state`) and writes ZERO external `.bin.zst` or legacy
    //    `.json.zst` sidecars.
    let cold_build = build_json(&root);
    assert_eq!(
        cold_build["delta_index_used"].as_bool(),
        Some(false),
        "initial cold build cannot use delta state: {cold_build}"
    );
    let delta_dir = devmap_store::reuse_cache::delta_reuse_dir(&root);
    assert!(
        !delta_dir.exists(),
        "standard cold build must not create external delta_reuse_dir at {}",
        delta_dir.display()
    );
    assert!(
        !reuse_dir(&root).exists(),
        "standard cold build must not create legacy reuse_dir at {}",
        reuse_dir(&root).display()
    );
    {
        let store = devmap_store::Store::open(devmap_extract::paths::store_path(&root)).unwrap();
        assert!(
            store.delta_file_state_count().unwrap() > 0,
            "cold build must populate SQLite delta_file_state"
        );
    }

    // 2. inc1: multi-language edits changing cross-file call edges and dead
    //    symbols across TS, Rust, Go, and Python while preserving global surfaces.
    std::fs::write(
        src.join("consumer.ts"),
        "import { compute, auxiliary } from './math';\n\
         export function runTs(n: number): number {\n\
           const a = compute(n);\n\
           return auxiliary(a);\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("caller.rs"),
        "use crate::helper::{rs_compute, rs_extra};\n\
         pub fn run_rs(v: i32) -> i32 {\n\
             let a = rs_compute(v);\n\
             rs_extra(a)\n\
         }\n",
    )
    .unwrap();
    std::fs::write(
        cmd.join("main.go"),
        "package main\n\nimport \"example.com/parity/pkg\"\n\nfunc main() { _ = pkg.Extra(123) }\n",
    )
    .unwrap();
    std::fs::write(
        py.join("app.py"),
        "from calc import py_compute, py_extra\n\n\
         def run_py(x):\n    y = py_compute(x)\n    return py_extra(y)\n",
    )
    .unwrap();

    let inc1 = build_json(&root);
    assert_eq!(
        inc1["delta_index_used"].as_bool(),
        Some(true),
        "inc1 must activate the SQLite delta fast path: {inc1}"
    );
    assert!(
        !delta_dir.exists() && !reuse_dir(&root).exists(),
        "incremental delta build must not write external sidecars"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-sidecar-inc1");

    // 3. inc2: chained edit on top of inc1-updated SQLite delta state (adding a
    //    new non-exported TS helper, adding a new Python symbol + cross-function
    //    call, and editing a Rust body) must still activate delta state and
    //    match a cold rebuild identically.
    std::fs::write(
        src.join("filler.ts"),
        "function fillerTsHelper(): number { return 40 + 2; }\n\
         export function fillerTs(): number {\n  return fillerTsHelper();\n}\n",
    )
    .unwrap();
    std::fs::write(
        py.join("calc.py"),
        "def py_compute(x):\n    return x + 10\n\n\
         def py_extra(x):\n    return x * 2\n\n\
         def py_bonus(x):\n    return py_compute(x)\n",
    )
    .unwrap();
    std::fs::write(
        src.join("helper.rs"),
        "pub fn rs_compute(v: i32) -> i32 {\n    let doubled = v + 1;\n    doubled\n}\n\
         pub fn rs_extra(v: i32) -> i32 { v * 3 }\n",
    )
    .unwrap();

    let inc2 = build_json(&root);
    assert_eq!(
        inc2["delta_index_used"].as_bool(),
        Some(true),
        "inc2 must activate the SQLite delta fast path: {inc2}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-sidecar-inc2");

    // 4. inc3: a new JS/TS export no other file imports is in none of the tables
    //    another file is resolved from, so it stays on the delta path.
    std::fs::write(
        src.join("filler.ts"),
        "function fillerTsHelper(): number { return 40 + 2; }\n\
         export function fillerTs(): number {\n  return fillerTsHelper();\n}\n\
         export function fillerTsExported(): number { return fillerTs(); }\n",
    )
    .unwrap();
    let inc3 = build_json(&root);
    assert_eq!(
        inc3["delta_index_used"].as_bool(),
        Some(true),
        "a new export under its own name must stay on the delta path: {inc3}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-sidecar-inc3");

    let _ = std::fs::remove_dir_all(&root);
}

/// A Go body edit that changes the file's length shifts every later function's
/// byte span. That is not a change of the package's surface: the build keeps the
/// delta path, and calls inside the shifted generic function and method (whose
/// type parameters are found by position) resolve as a cold build resolves them.
#[test]
fn a_length_changing_go_body_edit_uses_delta_state_and_matches_a_cold_build() {
    let root = scratch("delta-go-length");
    let pkg = root.join("pkg");
    let cmd = root.join("cmd");
    std::fs::create_dir_all(&pkg).unwrap();
    std::fs::create_dir_all(&cmd).unwrap();
    std::fs::write(root.join("go.mod"), "module example.com/shift\n\ngo 1.22\n").unwrap();
    let box_go = |compute: &str, pick: &str| {
        format!(
            "package pkg\n\n\
             type Tick struct{{}}\n\n\
             func (t Tick) Fire() int {{ return 1 }}\n\n\
             func (t Tick) Stop() int {{ return 0 }}\n\n\
             func Compute(x int) int {{\n{compute}}}\n\n\
             type Box[T any] struct {{ item T }}\n\n\
             func (b *Box[T]) Get() T {{ return b.item }}\n\n\
             func Pick[T any](b *Box[T]) T {{ {pick}return b.Get() }}\n"
        )
    };
    std::fs::write(pkg.join("box.go"), box_go("\treturn x + 1\n", "")).unwrap();
    std::fs::write(
        cmd.join("main.go"),
        "package main\n\nimport \"example.com/shift/pkg\"\n\n\
         func main() {\n\tb := &pkg.Box[pkg.Tick]{}\n\tpkg.Pick(b).Fire()\n\tb.Get().Fire()\n}\n",
    )
    .unwrap();
    // Enough untouched files that one edit is not most of the corpus.
    for i in 0..4 {
        std::fs::write(
            pkg.join(format!("filler{i}.go")),
            format!("package pkg\n\nfunc Filler{i}() int {{ return {i} }}\n"),
        )
        .unwrap();
    }
    build_json(&root);

    // The declaring file: an earlier function grows, the generic ones shift, and
    // the shifted generic function gains a call.
    std::fs::write(
        pkg.join("box.go"),
        box_go(
            "\ttotal := x\n\ttotal += 41\n\treturn total + Filler1()\n",
            "_ = Compute(2); ",
        ),
    )
    .unwrap();
    let inc1 = build_json(&root);
    assert_eq!(
        inc1["delta_index_used"].as_bool(),
        Some(true),
        "a body edit of any length must keep the delta path: {inc1}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-go-length-inc1");

    // The calling file, on top of the delta-updated state.
    std::fs::write(
        cmd.join("main.go"),
        "package main\n\nimport \"example.com/shift/pkg\"\n\n\
         func main() {\n\tb := &pkg.Box[pkg.Tick]{}\n\t_ = pkg.Compute(12345)\n\tpkg.Pick(b).Stop()\n\tb.Get().Fire()\n}\n",
    )
    .unwrap();
    let inc2 = build_json(&root);
    assert_eq!(
        inc2["delta_index_used"].as_bool(),
        Some(true),
        "a chained body edit must keep the delta path: {inc2}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-go-length-inc2");
    let edges = format!("{:?}", graph(&root));
    assert!(
        edges.contains("Tick.Stop") && edges.contains("Tick.Fire"),
        "the generic calls must resolve at all: {edges}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// SQLite delta reuse metadata must be invalidated whenever the extraction
/// schema version or stored generation payload identity changes, while
/// compatible schema versions continue reusing cached state without a
/// `binary_identity` stamp, and older `resolution-delta-*` directories are
/// pruned automatically.
#[test]
fn delta_sidecars_are_invalidated_on_extraction_schema_and_binary_stamp_mismatch() {
    let root = scratch("delta-sidecar-invalidation");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 1; }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { compute } from './math';\nexport function run(x: number): number { return compute(x); }\n",
    )
    .unwrap();

    build_json(&root);
    let db_path = devmap_extract::paths::store_path(&root);
    assert!(
        !devmap_store::reuse_cache::delta_reuse_dir(&root).exists(),
        "standard build must not create external resolution-delta-* dir"
    );

    // 1. Stale directory from an older EXTRACTION_SCHEMA_VERSION is removed on build.
    let stale_dir = devmap_extract::paths::state_dir(&root).join(format!(
        "resolution-delta-{}-ext0-zst1",
        devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH
    ));
    std::fs::create_dir_all(&stale_dir).unwrap();
    std::fs::write(stale_dir.join("stale.bin.zst"), b"stale").unwrap();
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 2; }\n",
    )
    .unwrap();
    let after_stale = build_json(&root);
    assert_eq!(
        after_stale["delta_index_used"].as_bool(),
        Some(true),
        "SQLite delta state remains valid while stale dir is pruned: {after_stale}"
    );
    assert!(
        !stale_dir.exists(),
        "stale resolution-delta-*-ext0-zst1 directory must be pruned"
    );

    // 2. Tampering extraction_schema_version in delta_resolution_meta invalidates delta path.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE delta_resolution_meta SET extraction_schema_version = '0' WHERE singleton = 1",
            [],
        )
        .unwrap();
    }
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 3; }\n",
    )
    .unwrap();
    let schema_mismatch = build_json(&root);
    assert_eq!(
        schema_mismatch["delta_index_used"].as_bool(),
        Some(false),
        "extraction_schema_version mismatch in delta_resolution_meta must invalidate delta path: {schema_mismatch}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-invalidated-schema");

    // 3. Subsequent edit with the freshly rewritten SQLite delta state activates
    //    delta again (no binary_identity stamp required across compatible builds).
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 5; }\n",
    )
    .unwrap();
    let recovered = build_json(&root);
    assert_eq!(
        recovered["delta_index_used"].as_bool(),
        Some(true),
        "after full fallback rewrites SQLite delta state, subsequent edit must reactivate delta: {recovered}"
    );

    // 4. Aging stored generation payloads to an older EXTRACTION_SCHEMA_VERSION
    //    must invalidate SQLite delta state and rebuild cleanly.
    age_stored_payloads(&root, Some("0.0.0:extract-v1"));
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 6; }\n",
    )
    .unwrap();
    let aged_store = build_json(&root);
    assert_eq!(
        aged_store["delta_index_used"].as_bool(),
        Some(false),
        "aged extraction schema in store must invalidate delta path: {aged_store}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-invalidated-aged-store");

    let _ = std::fs::remove_dir_all(&root);
}

/// Corrupt or header-mismatched SQLite delta blobs (`resolver_snapshot_blob`
/// and `delta_file_state.edges_blob`) must cause a clean fallback to full build
/// with exact cold-build parity.
#[test]
fn corrupt_or_header_mismatched_delta_sidecar_falls_back_cleanly_and_matches_cold() {
    let root = scratch("delta-sidecar-corrupt");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 1; }\n",
    )
    .unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { compute } from './math';\nexport function run(x: number): number { return compute(x); }\n",
    )
    .unwrap();

    build_json(&root);
    let db_path = devmap_extract::paths::store_path(&root);

    // Corrupt resolver_snapshot_blob with a mismatched header.
    let bad_frame = zstd::stream::encode_all(&b"DMRSLV01\x01\x00\x00\x00\x01\x000"[..], 1).unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE delta_resolution_meta SET resolver_snapshot_blob = ?1 WHERE singleton = 1",
            rusqlite::params![bad_frame],
        )
        .unwrap();
    }
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 2; }\n",
    )
    .unwrap();
    let fallback1 = build_json(&root);
    assert_eq!(
        fallback1["delta_index_used"].as_bool(),
        Some(false),
        "header-mismatched resolver_snapshot_blob must fall back cleanly: {fallback1}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-corrupt-resolver");

    // Corrupt delta_file_state.edges_blob with garbage bytes.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE delta_file_state SET edges_blob = ?1",
            rusqlite::params![b"not-valid-zstd".as_slice()],
        )
        .unwrap();
    }
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 3; }\n",
    )
    .unwrap();
    let fallback2 = build_json(&root);
    assert_eq!(
        fallback2["delta_index_used"].as_bool(),
        Some(false),
        "corrupt delta_file_state.edges_blob must fall back cleanly: {fallback2}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-corrupt-edges");

    let _ = std::fs::remove_dir_all(&root);
}

/// Multi-generation single-file edits must use SQLite delta reuse (writing
/// zero external `resolution-delta-*` sidecars), activate
/// `analyze_incremental`, and match a `--full` build across every query.
#[test]
fn delta_journal_and_incremental_analysis_parity_across_consecutive_generations() {
    let root = scratch("delta-journal-parity");
    let src = root.join("src");
    write_fixture(&src, 20);

    let cold = build_json(&root);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));
    assert_eq!(cold["incremental_analysis"].as_bool(), Some(false));

    let delta_dir = devmap_store::reuse_cache::delta_reuse_dir(&root);
    assert!(
        !delta_dir.exists(),
        "SQLite delta reuse must not create external resolution-delta sidecar directory"
    );

    // Consecutive single-file edits across 3 generations: must update only the
    // affected rows in SQLite `delta_file_state`, run `analyze_incremental`,
    // and match cold `--full` query answers identically.
    for step in 1..=3usize {
        let idx = 19 - (step - 1);
        std::fs::write(
            src.join(format!("mod_{idx}.py")),
            format!(
                "def leaf_{idx}():\n    return {val}\n\n\ndef caller_{idx}():\n    return leaf_{idx}() + {step}\n",
                val = idx + step * 10
            ),
        )
        .unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(true),
            "step {step} must use delta fast path: {out}"
        );
        assert_eq!(
            out["incremental_analysis"].as_bool(),
            Some(true),
            "step {step} must run analyze_incremental: {out}"
        );
        assert!(
            !delta_dir.exists(),
            "step {step} must not create external resolution-delta sidecar directory"
        );

        assert_full_build_and_query_parity_with_cold(&root, &format!("delta-journal-step-{step}"));
    }

    // Continue editing across several more generations to verify repeated
    // SQLite delta reuse and deferred maintenance stay in exact parity.
    for step in 4..=6usize {
        std::fs::write(
            src.join("mod_15.py"),
            format!(
                "def leaf_15():\n    return {step}\n\n\ndef caller_15():\n    return leaf_15() + {step}\n"
            ),
        )
        .unwrap();
        let out = build_json(&root);
        assert_eq!(out["delta_index_used"].as_bool(), Some(true));
        assert_eq!(out["incremental_analysis"].as_bool(), Some(true));
    }

    assert!(
        !delta_dir.exists(),
        "repeated SQLite delta builds must never create external delta sidecars"
    );
    assert_full_build_and_query_parity_with_cold(&root, "delta-journal-post-compaction");

    let _ = std::fs::remove_dir_all(&root);
}

/// Corrupted or truncated SQLite delta state (`seam_state_blob`) must trigger
/// a clean fallback to full resolution without damaging `devmap.sqlite`.
#[test]
fn corrupted_or_truncated_delta_journal_frame_falls_back_cleanly_without_damaging_store() {
    let root = scratch("delta-journal-corrupt");
    let src = root.join("src");
    write_fixture(&src, 10);

    build_json(&root);

    std::fs::write(
        src.join("mod_9.py"),
        "def leaf_9():\n    return 99\n\n\ndef caller_9():\n    return leaf_9() + 1\n",
    )
    .unwrap();
    let inc1 = build_json(&root);
    assert_eq!(inc1["delta_index_used"].as_bool(), Some(true));

    // Truncate `seam_state_blob` in `delta_resolution_meta` to simulate a
    // corrupted SQLite delta payload.
    {
        let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT seam_state_blob FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(bytes.len() > 16);
        conn.execute(
            "UPDATE delta_resolution_meta SET seam_state_blob = ?1 WHERE singleton = 1",
            rusqlite::params![&bytes[..bytes.len() / 2]],
        )
        .unwrap();
    }

    // Next edit must fall back cleanly without damaging devmap.sqlite.
    std::fs::write(
        src.join("mod_8.py"),
        "def leaf_8():\n    return 88\n\n\ndef caller_8():\n    return leaf_8() + 2\n",
    )
    .unwrap();
    let recovered = build_json(&root);
    assert_eq!(
        recovered["delta_index_used"].as_bool(),
        Some(false),
        "truncated seam_state_blob must fall back cleanly to full resolution: {recovered}"
    );

    let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok", "devmap.sqlite must remain intact");
    drop(conn);

    assert_full_build_and_query_parity_with_cold(&root, "delta-journal-corrupt-recovered");
    let _ = std::fs::remove_dir_all(&root);
}

/// Externally deleting a per-file row from SQLite `delta_file_state` must
/// trigger eligibility validation failure and a clean fallback to full
/// resolution with exact cold parity.
#[test]
fn external_reuse_dir_tampering_triggers_full_validation_and_fallback() {
    let root = scratch("reuse-dir-tamper");
    let src = root.join("src");
    write_fixture(&src, 10);

    build_json(&root);
    {
        let conn = rusqlite::Connection::open(db_path(&root)).unwrap();
        let deleted = conn
            .execute(
                "DELETE FROM delta_file_state WHERE file_id = (SELECT file_id FROM delta_file_state LIMIT 1)",
                [],
            )
            .unwrap();
        assert_eq!(deleted, 1, "cold build must populate delta_file_state rows");
    }

    std::fs::write(
        src.join("mod_9.py"),
        "def leaf_9():\n    return 123\n\n\ndef caller_9():\n    return leaf_9() + 3\n",
    )
    .unwrap();
    let out = build_json(&root);
    assert_eq!(
        out["delta_index_used"].as_bool(),
        Some(false),
        "missing delta_file_state row must fall back cleanly: {out}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "reuse-dir-tamper-recovered");

    let _ = std::fs::remove_dir_all(&root);
}

/// Old `DMRSLV02` snapshots (from before `FileIndexMeta` was removed from
/// `Resolver`) stored in `delta_resolution_meta.resolver_snapshot_blob` must
/// trigger a clean fallback to full indexing without errors or corrupt graphs,
/// and the subsequent `DMRSLV07` delta build must achieve exact query parity
/// with a cold `--full` build.
#[test]
fn dmrslv02_resolver_snapshot_falls_back_cleanly_then_delta_matches_cold() {
    let root = scratch("delta-dmrslv02-fallback");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 1; }\n",
    )
    .unwrap();
    std::fs::write(src.join("barrel.ts"), "export { compute } from './math';\n").unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { compute } from './barrel';\nexport function run(x: number): number { return compute(x); }\n",
    )
    .unwrap();

    build_json(&root);
    let db_path = devmap_extract::paths::store_path(&root);

    // Simulate an older DMRSLV02 resolver snapshot inside SQLite.
    let old_v2_frame =
        zstd::stream::encode_all(&b"DMRSLV02\x01\x00\x00\x00\x01\x000"[..], 1).unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE delta_resolution_meta SET resolver_snapshot_blob = ?1 WHERE singleton = 1",
            rusqlite::params![old_v2_frame],
        )
        .unwrap();
    }

    // Edit math.ts: must fall back cleanly from DMRSLV02 and write a fresh DMRSLV07 snapshot.
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 10; }\n",
    )
    .unwrap();
    let fallback = build_json(&root);
    assert_eq!(
        fallback["delta_index_used"].as_bool(),
        Some(false),
        "DMRSLV02 snapshot must fall back cleanly to full indexing: {fallback}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "dmrslv02-fallback");

    // Subsequent edit must take the DMRSLV07 delta fast path (computing prior
    // shared-table keys on demand from SQLite) and match a cold build on every query.
    std::fs::write(
        src.join("math.ts"),
        "function helper(x: number): number { return x * 2; }\nexport function compute(x: number): number { return helper(x) + 10; }\n",
    )
    .unwrap();
    let delta_build = build_json(&root);
    assert_eq!(
        delta_build["delta_index_used"].as_bool(),
        Some(true),
        "DMRSLV07 delta fast path should activate after fallback rebuild: {delta_build}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "dmrslv03-delta-parity");

    let _ = std::fs::remove_dir_all(&root);
}

/// Old `DMRSLV07` snapshots stored in `delta_resolution_meta.resolver_snapshot_blob`
/// must trigger a clean fallback to full indexing without errors or corrupt graphs,
/// write a fresh `DMRSLV08` snapshot, and the subsequent delta build must achieve
/// exact query parity with a cold `--full` build.
#[test]
fn dmrslv07_resolver_snapshot_falls_back_cleanly_then_delta_matches_cold() {
    let root = scratch("delta-dmrslv07-fallback");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 1; }\n",
    )
    .unwrap();
    std::fs::write(src.join("barrel.ts"), "export { compute } from './math';\n").unwrap();
    std::fs::write(
        src.join("consumer.ts"),
        "import { compute } from './barrel';\nexport function run(x: number): number { return compute(x); }\n",
    )
    .unwrap();

    build_json(&root);
    let db_path = devmap_extract::paths::store_path(&root);

    // Simulate an older DMRSLV07 resolver snapshot inside SQLite.
    let old_v7_frame =
        zstd::stream::encode_all(&b"DMRSLV07\x01\x00\x00\x00\x01\x000"[..], 1).unwrap();
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "UPDATE delta_resolution_meta SET resolver_snapshot_blob = ?1 WHERE singleton = 1",
            rusqlite::params![old_v7_frame],
        )
        .unwrap();
    }

    // Edit math.ts: must fall back cleanly from DMRSLV07 and write a fresh DMRSLV08 snapshot.
    std::fs::write(
        src.join("math.ts"),
        "export function compute(x: number): number { return x + 10; }\n",
    )
    .unwrap();
    let fallback = build_json(&root);
    assert_eq!(
        fallback["delta_index_used"].as_bool(),
        Some(false),
        "DMRSLV07 snapshot must fall back cleanly to full indexing: {fallback}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "dmrslv07-fallback");

    // Verify a fresh DMRSLV08 snapshot was written to the sidecar file.
    {
        let sidecar = db_path
            .parent()
            .expect("store dir")
            .join("resolver-snapshot.bin.zst");
        let blob = std::fs::read(&sidecar).expect("read resolver-snapshot.bin.zst");
        let decoded = zstd::stream::decode_all(blob.as_slice()).unwrap();
        assert_eq!(
            &decoded[..8],
            b"DMRSLV08",
            "fallback rebuild must persist a fresh DMRSLV08 snapshot"
        );
    }

    // Subsequent edit must take the DMRSLV08 delta fast path and match a cold build on every query.
    std::fs::write(
        src.join("math.ts"),
        "function helper(x: number): number { return x * 2; }\nexport function compute(x: number): number { return helper(x) + 10; }\n",
    )
    .unwrap();
    let delta_build = build_json(&root);
    assert_eq!(
        delta_build["delta_index_used"].as_bool(),
        Some(true),
        "DMRSLV08 delta fast path should activate after fallback rebuild: {delta_build}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "dmrslv08-delta-parity");

    let _ = std::fs::remove_dir_all(&root);
}

/// Go compiles every `.go` file of a directory, so one the index does not hold (a
/// gitignored generated file) makes the package's method set unknown and an
/// answer that rests on it is withheld. That comes from the disk and not from any
/// extraction, so an update in place must notice when it has changed.
#[test]
fn an_unindexed_go_file_that_comes_or_goes_beside_an_edit_matches_cold() {
    const HANDLER: &str =
        "package api\n\nfunc Handle(id string) {\n\tif job, ok := lookup(id); ok {\n\t\tjob.record(7)\n\t}\n}\n";
    let edge = |root: &std::path::Path| {
        graph(root)
            .iter()
            .any(|row| row.contains("handler.go::Handle") && row.contains("Job.record"))
    };
    for (label, starts_hidden, ends_hidden, edited, in_place) in [
        ("none", false, false, "api/handler.go", true),
        ("stays", true, true, "api/handler.go", true),
        ("comes", false, true, "api/handler.go", false),
        ("goes", true, false, "api/handler.go", false),
        ("comes-elsewhere", false, true, "web/page.ts", false),
    ] {
        let root = scratch(&format!("go-unindexed-{label}"));
        let write = |path: &str, source: &str| {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, source).unwrap();
        };
        let hidden = "package api\n\ntype Other struct{}\n\nfunc (Other) record(e int) {}\n";
        // An ignore file counts only inside a repository.
        std::fs::create_dir_all(&root).unwrap();
        let git = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .expect("git init");
        assert!(git.success());
        write(".gitignore", "zz_*.go\n");
        write("go.mod", "module example.com/x\n\ngo 1.27\n");
        write("api/handler.go", HANDLER);
        write(
            "api/job.go",
            "package api\n\ntype Job struct {\n\tbuf []int\n}\n\nfunc (j *Job) record(e int) {\n\tj.buf = append(j.buf, e)\n}\n",
        );
        write("web/page.ts", "export function page() { return 1; }\n");
        if starts_hidden {
            write("api/zz_gen.go", hidden);
        }
        build_json(&root);
        assert_eq!(edge(&root), !starts_hidden, "{label}: the fixture's edge");

        if ends_hidden {
            write("api/zz_gen.go", hidden);
        } else if starts_hidden {
            std::fs::remove_file(root.join("api/zz_gen.go")).unwrap();
        }
        // The edit stays inside a body: a new Go declaration changes what every
        // file of the package sees, and indexes in full whatever the disk says.
        let source = std::fs::read_to_string(root.join(edited)).unwrap();
        let (from, to) = if edited.ends_with(".go") {
            ("job.record(7)", "job.record(7)\n\t\tjob.record(8)")
        } else {
            ("return 1;", "return 2;")
        };
        assert!(source.contains(from), "{label}: {source}");
        write(edited, &source.replace(from, to));
        let out = build_json(&root);
        assert_eq!(edge(&root), !ends_hidden, "{label}: {out}");
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(in_place),
            "{label}: {out}"
        );
        assert_full_build_and_query_parity_with_cold(&root, &format!("go-unindexed-{label}"));
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Standard (non-LSP) builds write zero legacy per-file `.json.zst` reuse
/// blobs, cold or incremental; delta reuse state lives in the SQLite store.
#[test]
fn non_lsp_builds_do_not_emit_legacy_json_zst_reuse_blobs() {
    let root = scratch("non-lsp-no-legacy-reuse-blobs");
    write_independent_tree(&root);

    let cold = build_json(&root);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));

    let count_legacy_blobs = |dir: &std::path::Path| -> usize {
        match std::fs::read_dir(dir) {
            Ok(entries) => entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .is_some_and(|name| name.ends_with(".json.zst"))
                })
                .count(),
            Err(_) => 0,
        }
    };
    assert_eq!(
        count_legacy_blobs(&reuse_dir(&root)),
        0,
        "cold non-LSP build must not emit legacy per-file .json.zst blobs"
    );

    edit_last_module(&root);
    let inc = build_json(&root);
    assert_eq!(inc["delta_index_used"].as_bool(), Some(true));
    assert_eq!(
        count_legacy_blobs(&reuse_dir(&root)),
        0,
        "incremental non-LSP build must not emit legacy per-file .json.zst blobs"
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn recorded_dependencies(db: &std::path::Path) -> usize {
    let store = devmap_store::Store::open_read_only(db).unwrap();
    store.delta_dependency_count().unwrap()
}

/// The resolver snapshot a build keeps beside `db`, named by digest in
/// `delta_resolution_meta`.
fn resolver_snapshot_bytes(db: &std::path::Path) -> Vec<u8> {
    let path = devmap_store::resolver_snapshot_sidecar_path(db).unwrap();
    std::fs::read(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// A 1-file delta edit must NOT rewrite the resolver snapshot,
/// must record each file's dependencies and `delta_resolver_patches`, must replay
/// patches accurately across consecutive edits, must compact cleanly back to
/// zero patch rows at `DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD`, and must match
/// a cold `--full` build on every query.
#[test]
fn indexed_delta_tables_skip_snapshot_rewrite_replay_patches_compact_and_match_cold() {
    let root = scratch("indexed-delta-patches-compact");
    let src = root.join("src");
    write_fixture(&src, 20);

    let cold = build_json(&root);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));
    let cold_gen = cold["generation_id"].as_u64().unwrap() as i64;

    let db = db_path(&root);
    let (base_meta_gen, base_snapshot, base_dependencies): (i64, Vec<u8>, usize) = {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let g: i64 = conn
            .query_row(
                "SELECT generation_id FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let snapshot = resolver_snapshot_bytes(&db);
        assert!(!snapshot.is_empty());
        let patches: i64 = conn
            .query_row("SELECT COUNT(*) FROM delta_resolver_patches", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(patches, 0, "cold build must start with 0 resolver patches");
        let buckets = recorded_dependencies(&db);
        assert!(
            buckets > 0,
            "cold build must record what each file depends on"
        );
        (g, snapshot, buckets)
    };
    assert_eq!(base_meta_gen, cold_gen);

    // Edit 1..(threshold - 1): each 1-file edit appends a patch row and leaves
    // `delta_resolution_meta` and the resolver snapshot untouched. Every edit
    // declares a new name: one that changes nothing the resolver indexes
    // records no patch.
    let threshold = devmap_store::DELTA_RESOLVER_PATCH_COMPACT_THRESHOLD;
    for step in 1..threshold {
        let idx = 19 - (step % 5);
        std::fs::write(
            src.join(format!("mod_{idx}.py")),
            format!(
                "def leaf_{idx}():\n    return {val}\n\n\ndef caller_{idx}():\n    return leaf_{idx}() + {step}\n\n\ndef added_at_{step}():\n    return {step}\n",
                val = idx + step * 100
            ),
        )
        .unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(true),
            "step {step} must use SQLite delta fast path: {out}"
        );
        assert_eq!(
            out["files_resolved"].as_u64(),
            Some(1),
            "step {step} should only re-resolve the 1 edited file: {out}"
        );

        let conn = rusqlite::Connection::open(&db).unwrap();
        let meta_gen: i64 = conn
            .query_row(
                "SELECT generation_id FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            meta_gen, base_meta_gen,
            "step {step} must not update delta_resolution_meta before compaction"
        );
        assert_eq!(
            resolver_snapshot_bytes(&db),
            base_snapshot,
            "step {step} must not rewrite the resolver snapshot"
        );
        let patch_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM delta_resolver_patches", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            patch_count as usize, step,
            "step {step} must record exactly {step} pending resolver patch(es)"
        );
        drop(conn);

        if step <= 3 || step == threshold - 1 {
            assert_full_build_and_query_parity_with_cold(
                &root,
                &format!("indexed-delta-step-{step}"),
            );
        }
    }

    // Step == threshold: compaction must rewrite `delta_resolution_meta` to the
    // new generation and clear `delta_resolver_patches` back to 0 rows.
    std::fs::write(
        src.join("mod_19.py"),
        "def leaf_19():\n    return 99999\n\n\ndef caller_19():\n    return leaf_19() + 16\n\n\ndef added_last():\n    return 16\n",
    )
    .unwrap();
    let compacted = build_json(&root);
    assert_eq!(
        compacted["delta_index_used"].as_bool(),
        Some(true),
        "compaction step must still use delta fast path: {compacted}"
    );
    let compacted_gen = compacted["generation_id"].as_u64().unwrap() as i64;
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let meta_gen: i64 = conn
            .query_row(
                "SELECT generation_id FROM delta_resolution_meta WHERE singleton = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            meta_gen, compacted_gen,
            "compaction must advance delta_resolution_meta.generation_id"
        );
        let patches_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM delta_resolver_patches", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            patches_after, 0,
            "compaction must clear delta_resolver_patches back to 0 rows"
        );
        let patch_meta_after: i64 = conn
            .query_row("SELECT COUNT(*) FROM delta_patch_meta", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            patch_meta_after, 0,
            "compaction must clear delta_patch_meta"
        );
        assert_eq!(
            recorded_dependencies(&db),
            base_dependencies,
            "the recorded dependencies must remain bounded across edits"
        );
    }
    assert_full_build_and_query_parity_with_cold(&root, "indexed-delta-post-compaction");

    // Verify clean fallback if a `deps_blob` is cut short or
    // `delta_resolver_patches` is corrupted.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let cut = conn
            .execute(
                "UPDATE delta_file_state
                    SET deps_blob = substr(deps_blob, 1, length(deps_blob) - 2)
                  WHERE length(deps_blob) > 8",
                [],
            )
            .unwrap();
        assert!(cut > 0);
    }
    std::fs::write(
        src.join("mod_18.py"),
        "def leaf_18():\n    return 1818\n\n\ndef caller_18():\n    return leaf_18() + 1\n",
    )
    .unwrap();
    let fallback_deps = build_json(&root);
    assert_eq!(
        fallback_deps["delta_index_used"].as_bool(),
        Some(false),
        "a truncated deps_blob must fall back cleanly to full build: {fallback_deps}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "indexed-delta-truncated-deps-fallback");

    // Corrupt a pending patch row's JSON and verify clean fallback.
    std::fs::write(
        src.join("mod_17.py"),
        "def leaf_17():\n    return 1717\n\n\ndef caller_17():\n    return leaf_17() + 1\n",
    )
    .unwrap();
    let patched = build_json(&root);
    assert_eq!(patched["delta_index_used"].as_bool(), Some(true));
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE delta_resolver_patches SET prior_hashes_json = '{not-json'",
            [],
        )
        .unwrap();
    }
    std::fs::write(
        src.join("mod_16.py"),
        "def leaf_16():\n    return 1616\n\n\ndef caller_16():\n    return leaf_16() + 1\n",
    )
    .unwrap();
    let fallback_patch = build_json(&root);
    assert_eq!(
        fallback_patch["delta_index_used"].as_bool(),
        Some(false),
        "corrupt delta_resolver_patches row must fall back cleanly: {fallback_patch}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "indexed-delta-corrupt-patch-fallback");

    let _ = std::fs::remove_dir_all(&root);
}

/// A 1-file body-only delta build must keep Stage 2 and Stage 3 scoped to
/// affected files: it decodes only the affected `delta_file_state` and
/// `file_payloads.extraction_json` rows, skips re-encoding and rewriting
/// `delta_resolution_meta.resolver_snapshot_blob`, and matches a cold build on
/// every query. A subsequent surface-mutating edit must rewrite the resolver
/// snapshot, fall back lazily to full-corpus analysis if needed, and still
/// match a cold build on every query.
#[test]
fn scoped_stage2_stage3_decodes_only_affected_rows_and_matches_cold() {
    let root = scratch("scoped-stage2-stage3");
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();

    // Build a 16-file TypeScript corpus with cross-file imports and calls so
    // unaffected files >> affected files.
    std::fs::write(
        src.join("base.ts"),
        "export function computeBase(x: number): number {\n    return x + 1;\n}\n",
    )
    .unwrap();
    for i in 0..14 {
        std::fs::write(
            src.join(format!("mod_{i:02}.ts")),
            format!(
                "import {{ computeBase }} from './base';\n\
                 export function work_{i:02}(v: number): number {{\n\
                     return computeBase(v) + {i};\n\
                 }}\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        src.join("entry.ts"),
        "import { work_00 } from './mod_00';\n\
         import { work_13 } from './mod_13';\n\
         export function main(): number {\n\
             return work_00(1) + work_13(2);\n\
         }\n",
    )
    .unwrap();

    let cold = build_json(&root);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));
    assert_eq!(cold["files_indexed"].as_u64(), Some(16));

    // The persisted resolver snapshot after the cold build.
    let db_path = db_path(&root);
    let snapshot_before = resolver_snapshot_bytes(&db_path);
    assert!(!snapshot_before.is_empty());

    // 1. Comment/non-structural edit to a single file (the steady-state `inc2`
    //    pattern): must stay strictly scoped in Stage 2, Stage 3, and Stage 4,
    //    decode only 1 delta_file_state row and 1 extraction_json row, and
    //    skip re-encoding/overwriting resolver_snapshot_blob.
    std::fs::write(
        src.join("mod_07.ts"),
        "import { computeBase } from './base';\n\
         export function work_07(v: number): number {\n\
             return computeBase(v) + 7;\n\
         }\n\
         // scoped delta edit\n",
    )
    .unwrap();

    let inc_body = build_json(&root);
    assert_eq!(
        inc_body["delta_index_used"].as_bool(),
        Some(true),
        "comment edit should use delta fast path: {inc_body}"
    );
    assert_eq!(
        inc_body["incremental_analysis"].as_bool(),
        Some(true),
        "comment edit should use incremental analysis: {inc_body}"
    );
    assert_eq!(
        inc_body["persist_fast_path"]["scoped_stage2_stage3"].as_bool(),
        Some(true),
        "comment edit should keep Stage 2 and Stage 3 scoped: {inc_body}"
    );
    assert_eq!(
        inc_body["persist_fast_path"]["scoped_digests"].as_bool(),
        Some(true),
        "comment edit should use scoped digests in Stage 4: {inc_body}"
    );
    assert_eq!(
        inc_body["persist_fast_path"]["delta_file_state_rows_decoded"].as_u64(),
        Some(1),
        "1-file edit must decode only 1 delta_file_state row, not all 16: {inc_body}"
    );
    assert_eq!(
        inc_body["persist_fast_path"]["extraction_json_decodes"].as_u64(),
        Some(0),
        "1-file edit must decode 0 file_payloads.extraction_json rows, not all 16: {inc_body}"
    );
    assert_eq!(
        inc_body["persist_fast_path"]["resolver_snapshot_rewritten"].as_bool(),
        Some(false),
        "edit with no resolver mutations must skip re-encoding resolver_snapshot_blob: {inc_body}"
    );
    assert_eq!(
        resolver_snapshot_bytes(&db_path),
        snapshot_before,
        "the resolver snapshot must be preserved untouched when the resolver did not mutate"
    );
    assert_full_build_and_query_parity_with_cold(&root, "scoped-stage2-stage3-comment-edit");

    // 2. Body edit that shifts symbol spans and introduces a local binding:
    //    must fall back lazily in Stage 3 and match a cold build on every query.
    std::fs::write(
        src.join("mod_07.ts"),
        "import { computeBase } from './base';\n\
         export function work_07(v: number): number {\n\
             const adjusted = v * 3;\n\
             return computeBase(adjusted) + 7;\n\
         }\n",
    )
    .unwrap();
    let inc_span = build_json(&root);
    assert_eq!(
        inc_span["delta_index_used"].as_bool(),
        Some(true),
        "body span edit should still use delta fast path: {inc_span}"
    );
    assert_eq!(
        inc_span["incremental_analysis"].as_bool(),
        Some(true),
        "body span edit should use incremental analysis via lazy fallback: {inc_span}"
    );
    assert_full_build_and_query_parity_with_cold(&root, "scoped-stage2-stage3-body-span-edit");

    // 3. Delta-index-mutating edit (adds a private helper and calls it):
    //    stays on the delta resolver index, records a resolver patch beside the
    //    snapshot, falls back lazily in Stage 3, and matches a cold build on every query.
    std::fs::write(
        src.join("mod_07.ts"),
        "import { computeBase } from './base';\n\
         function helper_07(v: number): number { return v + 42; }\n\
         export function work_07(v: number): number {\n\
             return computeBase(helper_07(v)) + 7;\n\
         }\n",
    )
    .unwrap();

    let inc_surface = build_json(&root);
    assert_eq!(
        inc_surface["delta_index_used"].as_bool(),
        Some(true),
        "surface edit should still use delta resolver index: {inc_surface}"
    );
    assert_eq!(
        inc_surface["persist_fast_path"]["resolver_snapshot_rewritten"].as_bool(),
        Some(false),
        "a narrow edit must not rewrite the resolver snapshot: {inc_surface}"
    );
    let patches: i64 = rusqlite::Connection::open(&db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM delta_resolver_patches", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert!(patches > 0, "the edit must be recorded as a resolver patch");
    assert_full_build_and_query_parity_with_cold(&root, "scoped-stage2-stage3-surface-edit");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn patched_wired_to_edges_three_generation_parity_with_cold() {
    fn subsystem_edges(root: &std::path::Path) -> Vec<(String, String, i64)> {
        let conn = rusqlite::Connection::open(db_path(root)).unwrap();
        let gen_id: i64 = conn
            .query_row("SELECT MAX(id) FROM generations", [], |r| r.get(0))
            .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT source_subsystem, target_subsystem, edge_count
                   FROM generation_subsystem_edges
                  WHERE generation_id = ?1
                  ORDER BY source_subsystem, target_subsystem",
            )
            .unwrap();
        stmt.query_map([gen_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    fn run_case(label: &str, start_wired: bool) {
        let root = scratch(label);
        let _ = std::fs::remove_dir_all(&root);
        let rust_src = root.join("rust").join("src");
        let go_runner = root.join("go").join("runner");
        let ts_src = root.join("src");
        std::fs::create_dir_all(&rust_src).unwrap();
        std::fs::create_dir_all(&go_runner).unwrap();
        std::fs::create_dir_all(&ts_src).unwrap();

        std::fs::write(
            root.join("rust").join("Cargo.toml"),
            "[package]\nname = \"worker-pkg\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [[bin]]\nname = \"worker-bin\"\npath = \"src/main.rs\"\n",
        )
        .unwrap();
        std::fs::write(
            rust_src.join("main.rs"),
            "fn run_worker() -> i32 { 42 }\nfn main() { let _ = run_worker(); }\n",
        )
        .unwrap();

        std::fs::write(
            root.join("go.mod"),
            "module example.com/wiredparity\n\ngo 1.22\n",
        )
        .unwrap();
        std::fs::write(
            go_runner.join("runner.go"),
            "package runner\n\nimport \"os/exec\"\n\nfunc Run(binary string) {\n\t_ = exec.Command(binary, \"--check\")\n}\n",
        )
        .unwrap();

        std::fs::write(
            ts_src.join("math.ts"),
            "export function compute(x: number): number { return x + 1; }\n",
        )
        .unwrap();
        std::fs::write(
            ts_src.join("consumer.ts"),
            "import { compute } from './math';\nexport function runTs(n: number): number { return compute(n); }\n",
        )
        .unwrap();

        // Keep `const identity` as the same Go symbol (so `global_surface_hash`
        // stays stable and the delta fast path applies) while toggling a
        // private TypeScript helper in `src/math.ts` so Gen 2 mutates the
        // resolver index and writes a narrow patch row into
        // `delta_resolver_patches` + `delta_patch_meta`, leaving
        // `delta_resolution_meta.wired_to_edges_blob` at Gen 1.
        let write_state = |wired: bool, helper_suffix: &str| {
            let hints = if wired {
                "package runner\n\nconst identity = \"worker-bin\"\n"
            } else {
                "package runner\n\nconst identity = \"other-tool\"\n"
            };
            std::fs::write(go_runner.join("hints.go"), hints).unwrap();
            std::fs::write(
                ts_src.join("math.ts"),
                format!(
                    "function helper_{helper_suffix}(v: number): number {{ return v; }}\n\
                     export function compute(x: number): number {{ return helper_{helper_suffix}(x) + 1; }}\n"
                ),
            )
            .unwrap();
        };

        // Gen 1 (cold): base state (`start_wired`).
        write_state(start_wired, "gen1");
        let gen1 = build_json(&root);
        assert_eq!(
            gen1["delta_index_used"].as_bool(),
            Some(false),
            "{label}: gen1 must be a cold build: {gen1}"
        );

        // Gen 2 (narrow incremental): flip `hints.go` to `!start_wired` and
        // mutate a private TS helper in `src/math.ts`, writing the updated
        // `WiredTo` edges only to `delta_patch_meta`.
        write_state(!start_wired, "gen2");
        let gen2 = build_json(&root);
        assert_eq!(
            gen2["delta_index_used"].as_bool(),
            Some(true),
            "{label}: gen2 must use delta fast path: {gen2}"
        );
        {
            let store = devmap_store::Store::open(db_path(&root)).unwrap();
            assert!(
                store.delta_resolver_patch_count().unwrap() > 0,
                "{label}: gen2 precondition failed: expected narrow resolver patch row"
            );
        }

        // Gen 3 (narrow incremental): revert ONLY `hints.go` back to
        // `start_wired` (leaving `src/math.ts` unchanged so symbol spans stay
        // identical and Stage 2/3 remain eligible for the scoped fast path).
        // If delta edge loaders read stale `delta_resolution_meta` instead of
        // `delta_patch_meta`, prev_wired_to == new_wired_to and scoped guards
        // skip full-corpus fallback, diverging from a clean build.
        write_state(start_wired, "gen2");
        let gen3 = build_json(&root);
        assert_eq!(
            gen3["delta_index_used"].as_bool(),
            Some(true),
            "{label}: gen3 must use delta fast path: {gen3}"
        );

        let inc_edges = graph(&root);
        let wired_count = inc_edges
            .iter()
            .filter(|row| row.contains("WiredTo"))
            .count();
        let expected_wired = usize::from(start_wired);
        assert_eq!(
            wired_count, expected_wired,
            "{label}: expected {expected_wired} WiredTo edge(s) after gen3, got {inc_edges:?}"
        );

        // Full store + standard CLI parity check against a clean cold build.
        assert_full_build_and_query_parity_with_cold(&root, label);

        // Additional cross-language parity checks: `generation_subsystem_edges`,
        // `devmap architecture`, `devmap impact`, and `devmap deps` on the
        // process-invocation seam endpoints.
        let cold_root = scratch(&format!("{label}-extra-cold"));
        let _ = std::fs::remove_dir_all(&cold_root);
        copy_tree(&root, &cold_root);
        build(&cold_root);

        assert_eq!(
            subsystem_edges(&root),
            subsystem_edges(&cold_root),
            "{label}: generation_subsystem_edges diverged between incremental and cold build"
        );
        for query_args in [
            &["architecture"][..],
            &["impact", "rust/src/main.rs"][..],
            &["deps", "go/runner/runner.go"][..],
        ] {
            assert_eq!(
                run_query_json(&root, query_args),
                run_query_json(&cold_root, query_args),
                "{label}: CLI query {:?} diverged between incremental and cold build",
                query_args
            );
        }

        let _ = std::fs::remove_dir_all(&cold_root);
        let _ = std::fs::remove_dir_all(&root);
    }

    // Case A: 0 -> 1 -> 0 WiredTo edges
    run_case("wired-to-3gen-case-a-0-1-0", false);
    // Case B: 1 -> 0 -> 1 WiredTo edges
    run_case("wired-to-3gen-case-b-1-0-1", true);
}

/// A contract node is an edge whose source is the node, not a file, so it is in
/// no file's stored share of the resolution. A build that puts the whole graph
/// together from those shares has to add every contract node back.
///
/// The broken script makes the stored status `Partial`. The scoped analysis
/// carries a status that only files cause, and refuses this edit because its
/// facts changed, so the edit takes the path that reassembles the graph.
#[test]
fn an_incremental_build_keeps_every_contract_node() {
    let root = scratch("contract-nodes");
    for dir in ["src", "contracts", "scripts"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for (path, text) in [
        (
            "Cargo.toml",
            "[package]\nname = \"shapes\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "contracts/shape.schema.json",
            "{\n  \"$id\": \"shape.v1\",\n  \"type\": \"object\"\n}\n",
        ),
        (
            "contracts/other.schema.json",
            "{\n  \"$id\": \"other.v1\"\n}\n",
        ),
        (
            "scripts/clean.py",
            "def tidy():\n    return 1\n\n\ndef neat():\n    return tidy()\n",
        ),
        (
            "scripts/broken.py",
            "def ok():\n    return 1\n\n\n?? !! ))) (((\n\n\ndef after():\n    return ok()\n",
        ),
        (
            "src/lib.rs",
            "pub mod first;\npub mod hub;\npub mod named;\n",
        ),
        (
            "src/hub.rs",
            "pub fn bump() -> u32 {\n    1\n}\n\npub fn peek() -> u32 {\n    2\n}\n",
        ),
        (
            "src/first.rs",
            "use crate::hub::{bump, peek};\n\npub fn run() -> u32 {\n    bump()\n}\n",
        ),
        (
            "src/named.rs",
            "pub const SHAPE: &str = \"contracts/shape.schema.json\";\n\n\
             pub fn lone() -> usize {\n    SHAPE.len()\n}\n",
        ),
    ] {
        std::fs::write(root.join(path), text).unwrap();
    }
    let contract_rows = |rows: &[String]| -> Vec<String> {
        rows.iter()
            .filter(|row| row.contains("contract:"))
            .cloned()
            .collect()
    };
    build(&root);
    let nodes = contract_rows(&graph(&root));
    for contract in ["shape", "other"] {
        assert!(
            nodes.iter().any(|row| row
                .matches(&format!("contract:contracts/{contract}.schema.json"))
                .count()
                >= 2),
            "the cold build must write the node of {contract}: {nodes:?}"
        );
    }

    // One more call, in a file that names no contract.
    std::fs::write(
        root.join("src/first.rs"),
        "use crate::hub::{bump, peek};\n\npub fn run() -> u32 {\n    bump() + peek()\n}\n",
    )
    .unwrap();
    let out = build_json(&root);
    assert_eq!(out["delta_index_used"].as_bool(), Some(true), "{out}");
    assert_eq!(
        out["persist_fast_path"]["scoped_stage2_stage3"].as_bool(),
        Some(false),
        "the edit must take the path that reassembles the graph: {out}"
    );
    assert_eq!(contract_rows(&graph(&root)), nodes);
    let cold = scratch("contract-nodes-cold");
    assert_eq!(graph(&root), cold_generation(&root, &cold).0);

    let _ = std::fs::remove_dir_all(&cold);
    let _ = std::fs::remove_dir_all(&root);
}

/// A tree and one edit of it: what it is, whether the edited file alone may be
/// indexed again, the file and its new text.
type TreeEdit = (&'static str, bool, &'static str, &'static str);

/// Build `files`, then each edit in turn on top of the last, and hold the store
/// to a cold build of the same tree after every one.
fn assert_edits_match_cold(label: &str, files: &[(&str, &str)], edits: &[TreeEdit]) {
    let root = scratch(label);
    let write = |path: &str, text: &str| {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    for (path, text) in files {
        write(path, text);
    }
    build(&root);
    for (what, by_delta, path, text) in edits {
        write(path, text);
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(*by_delta),
            "{label}, {what}: {out}"
        );
        let cold = scratch(&format!("{label}-cold"));
        copy_tree(&root, &cold);
        build(&cold);
        assert_eq!(node_rows(&root), node_rows(&cold), "{label}, {what}: nodes");
        assert_eq!(graph(&root), graph(&cold), "{label}, {what}: edges");
        assert_eq!(
            unresolved_rows(&root),
            unresolved_rows(&cold),
            "{label}, {what}: unresolved"
        );
        assert_eq!(dead(&root), dead(&cold), "{label}, {what}: dead symbols");
        let _ = std::fs::remove_dir_all(&cold);
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// What a file's imports bind is read off the files they name when it is
/// indexed, so an edit that moves one of those names is no edit of one file.
/// Each of these kept an edge a cold build does not have, or lacked one it has.
#[test]
fn an_edit_that_moves_what_another_file_binds_matches_a_cold_build() {
    assert_edits_match_cold(
        "py-init-retarget",
        &[
            ("pkg/__init__.py", "from .a import f\n"),
            ("pkg/a.py", "def f():\n    return 1\n"),
            ("pkg/b.py", "def f():\n    return 2\n"),
            (
                "user.py",
                "from pkg import f\n\ndef go():\n    return f()\n",
            ),
        ],
        &[
            ("retarget", false, "pkg/__init__.py", "from .b import f\n"),
            ("lift nothing", false, "pkg/__init__.py", "X = 1\n"),
        ],
    );
    assert_edits_match_cold(
        "py-target-gains-name",
        &[
            ("pkg/__init__.py", "X = 1\n"),
            ("pkg/cmd.py", "def run():\n    return 1\n"),
            (
                "user.py",
                "from pkg import cmd\n\ndef go():\n    return cmd()\n",
            ),
        ],
        &[(
            "a name of its submodule",
            false,
            "pkg/__init__.py",
            "X = 1\ndef cmd():\n    return 2\n",
        )],
    );
    assert_edits_match_cold(
        "py-star-gain",
        &[
            ("m.py", "def b():\n    return 1\n"),
            ("user.py", "from m import *\n\ndef go():\n    return a()\n"),
            ("lone.py", "def one():\n    return 1\n"),
        ],
        &[
            (
                "a function",
                false,
                "m.py",
                "def b():\n    return 1\ndef a():\n    return 1\n",
            ),
            (
                "a body",
                true,
                "m.py",
                "def b():\n    return a()\ndef a():\n    return 1\n",
            ),
            (
                "a function no file imports",
                true,
                "lone.py",
                "def one():\n    return two()\ndef two():\n    return 1\n",
            ),
        ],
    );
    assert_edits_match_cold(
        "py-class-gain",
        &[
            ("m.py", "def b():\n    return 1\n"),
            (
                "user.py",
                "from m import K\n\ndef go():\n    k = K()\n    return k.run()\n",
            ),
        ],
        &[(
            "the class",
            false,
            "m.py",
            "def b():\n    return 1\nclass K:\n    def run(self):\n        return 1\n",
        )],
    );
    assert_edits_match_cold(
        "rs-super-glob",
        &[
            ("src/lib.rs", "pub mod m;\n"),
            ("src/m.rs", "pub fn b() {}\nmod t;\n"),
            ("src/m/t.rs", "use super::*;\npub fn go() { a(); }\n"),
        ],
        &[
            (
                "a private function",
                false,
                "src/m.rs",
                "pub fn b() {}\nfn a() {}\nmod t;\n",
            ),
            ("and gone", false, "src/m.rs", "pub fn b() {}\nmod t;\n"),
        ],
    );
    assert_edits_match_cold(
        "ts-unexported-gain",
        &[
            ("m.ts", "export function b() { return 1; }\n"),
            (
                "user.ts",
                "import { a } from './m';\nexport function go() { return a.x(); }\n",
            ),
        ],
        &[(
            "an object nothing exports",
            false,
            "m.ts",
            "export function b() { return 1; }\nconst a = { x() { return 1; } };\n",
        )],
    );
    assert_edits_match_cold(
        "py-type-uniqueness",
        &[
            (
                "a.py",
                "class Engine:\n    def go(self):\n        return 1\n",
            ),
            ("other.py", "X = 1\n"),
            ("use.py", "def f():\n    y = Engine()\n    y.go()\n"),
        ],
        &[
            (
                "a second class of the name",
                false,
                "other.py",
                "class Engine:\n    def stop(self):\n        return 1\n",
            ),
            ("and gone", false, "other.py", "X = 2\n"),
        ],
    );
}

/// A workspace whose member `pk/a` has its `package.json` behind an ignore
/// rule: discovery never admits the file, the manifest pass reads it anyway.
fn write_ignored_member_workspace(root: &std::path::Path, member_manifest: &str) {
    std::fs::create_dir_all(root.join("pk/a/src")).unwrap();
    std::fs::create_dir_all(root.join("pk/b/src")).unwrap();
    std::fs::write(
        root.join("package.json"),
        "{\"name\":\"root\",\"private\":true,\"workspaces\":[\"pk/*\"]}",
    )
    .unwrap();
    std::fs::write(root.join(".gitignore"), "pk/a/package.json\n").unwrap();
    std::fs::write(root.join("pk/a/package.json"), member_manifest).unwrap();
    for file in ["i", "j", "sub_i", "sub_j"] {
        std::fs::write(
            root.join(format!("pk/a/src/{file}.ts")),
            "export function fa() { return 1; }\nexport function fs() { return 2; }\n",
        )
        .unwrap();
    }
    std::fs::write(
        root.join("pk/b/package.json"),
        "{\"name\":\"@x/b\",\"main\":\"src/i.ts\",\"dependencies\":{\"@x/a\":\"*\"}}",
    )
    .unwrap();
    std::fs::write(
        root.join("pk/b/src/i.ts"),
        "import { fa } from \"@x/a\";\nimport { fs } from \"@x/a/sub\";\n\
         export function fb() { return fa() + fs(); }\n",
    )
    .unwrap();
    if !root.join(".git").exists() {
        let init = Command::new("git")
            .args(["init", "-q", "."])
            .current_dir(root)
            .output()
            .expect("git init");
        assert!(init.status.success(), "git init failed");
    }
}

/// No file hash covers a manifest discovery never admits, and the package
/// fingerprint holds a member's name and directory, not its entry points. An
/// edit of `main` or of an `exports` target in such a manifest must still stop
/// the build from answering "unchanged" over edges bound through the old one.
#[test]
fn an_edit_of_an_ignored_member_manifest_is_not_an_unchanged_tree() {
    let manifest = |main: &str, sub: &str| {
        format!(
            "{{\"name\":\"@x/a\",\"exports\":{{\".\":\"./src/{main}.ts\",\"./sub\":\"./src/{sub}.ts\"}}}}"
        )
    };
    let calls = |root: &std::path::Path| -> Vec<String> {
        graph(root)
            .into_iter()
            .filter(|row| row.starts_with("pk/b/src/i.ts::fb>") && row.contains(":Calls:"))
            .collect()
    };
    let root = scratch("ignored-member");
    write_ignored_member_workspace(&root, &manifest("i", "sub_i"));
    build(&root);
    let first = calls(&root);
    assert!(
        first.iter().any(|row| row.contains(">pk/a/src/i.ts::fa:"))
            && first
                .iter()
                .any(|row| row.contains(">pk/a/src/sub_i.ts::fs:")),
        "the ignored member's manifest links its entry points: {first:?}"
    );
    let again = build_json(&root);
    assert_eq!(
        again["unchanged"].as_bool(),
        Some(true),
        "an untouched tree with an ignored member is still unchanged: {again}"
    );

    // The package entry point.
    std::fs::write(root.join("pk/a/package.json"), manifest("j", "sub_i")).unwrap();
    let out = build_json(&root);
    assert_ne!(
        out["unchanged"].as_bool(),
        Some(true),
        "`main` moved: {out}"
    );
    let moved = calls(&root);
    assert!(
        moved.iter().any(|row| row.contains(">pk/a/src/j.ts::fa:")),
        "the call follows the new entry point: {moved:?}"
    );
    let settled = build_json(&root);
    assert_eq!(settled["unchanged"].as_bool(), Some(true), "{settled}");
    assert_matches_cold(&root);

    // An `exports` subpath target.
    std::fs::write(root.join("pk/a/package.json"), manifest("j", "sub_j")).unwrap();
    let out = build_json(&root);
    assert_ne!(
        out["unchanged"].as_bool(),
        Some(true),
        "a subpath moved: {out}"
    );
    let moved = calls(&root);
    assert!(
        moved
            .iter()
            .any(|row| row.contains(">pk/a/src/sub_j.ts::fs:")),
        "the call follows the new subpath target: {moved:?}"
    );
    assert_matches_cold(&root);

    let _ = std::fs::remove_dir_all(&root);
}

/// A generated config a project's own `tsconfig.json` extends (SvelteKit's
/// `.svelte-kit/tsconfig.json`) is as invisible to discovery, and its `paths`
/// decide what an aliased import binds.
#[test]
fn an_edit_of_an_ignored_config_reached_through_extends_is_not_an_unchanged_tree() {
    let generated = |target: &str| {
        format!(
            "{{\"compilerOptions\":{{\"baseUrl\":\"..\",\"paths\":{{\"@lib/*\":[\"{target}/*\"]}}}}}}"
        )
    };
    let root = scratch("ignored-extends");
    for dir in ["a", "b", "gen"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    for dir in ["a", "b"] {
        std::fs::write(
            root.join(dir).join("m.ts"),
            "export function f() { return 1; }\n",
        )
        .unwrap();
    }
    std::fs::write(root.join(".gitignore"), "gen\n").unwrap();
    std::fs::write(
        root.join("tsconfig.json"),
        "{\"extends\":\"./gen/tsconfig.json\"}",
    )
    .unwrap();
    std::fs::write(
        root.join("u.ts"),
        "import { f } from '@lib/m';\nexport function go() { return f(); }\n",
    )
    .unwrap();
    let init = Command::new("git")
        .args(["init", "-q", "."])
        .current_dir(&root)
        .output()
        .expect("git init");
    assert!(init.status.success(), "git init failed");
    for target in ["a", "b", "a"] {
        std::fs::write(root.join("gen/tsconfig.json"), generated(target)).unwrap();
        build(&root);
        let bound = format!(">{target}/m.ts::f:");
        let edges = graph(&root);
        assert!(
            edges
                .iter()
                .any(|row| row.starts_with("u.ts::go>") && row.contains(&bound)),
            "the alias maps to `{target}`: {edges:?}"
        );
        assert_matches_cold(&root);
        let settled = build_json(&root);
        assert_eq!(settled["unchanged"].as_bool(), Some(true), "{settled}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// What is above an object shape moves where it is written and not what it
/// holds, so only a changed shape, or a changed name of another file's import,
/// indexes the corpus again.
#[test]
fn an_edit_above_an_object_shape_stays_on_the_delta_path() {
    const SHAPE: &str = "export function key(n: number): number { return n; }
export type Api = { load: () => number; save: () => void };
export function makeApi(): Api {
  const load = () => key(1);
  function save() {}
  return { load, save };
}
";
    assert_edits_match_cold(
        "shape-moves",
        &[
            ("src/shape.ts", SHAPE),
            (
                "src/use.ts",
                "import { key, makeApi } from \"./shape\";
export function use(): number {
  const api = makeApi();
  api.save();
  return api.load() + key(2);
}
",
            ),
        ],
        &[
            (
                "a comment above",
                true,
                "src/shape.ts",
                "// a longer first line
export function key(n: number): number { return n; }
export type Api = { load: () => number; save: () => void };
export function makeApi(): Api {
  const load = () => key(1);
  function save() {}
  return { load, save };
}
",
            ),
            (
                "a longer body above",
                true,
                "src/shape.ts",
                "export function key(n: number): number { const twice = n * 2; return twice; }
export type Api = { load: () => number; save: () => void };
export function makeApi(): Api {
  const load = () => key(1);
  function save() {}
  return { load, save };
}
",
            ),
            (
                "a private function above",
                true,
                "src/shape.ts",
                "function added(): number { return 1; }
export function key(n: number): number { return added(); }
export type Api = { load: () => number; save: () => void };
export function makeApi(): Api {
  const load = () => key(1);
  function save() {}
  return { load, save };
}
",
            ),
            (
                "another member",
                false,
                "src/shape.ts",
                "export function key(n: number): number { return n; }
export type Api = { load: () => number; save: () => void; extra: () => void };
export function makeApi(): Api {
  const load = () => key(1);
  function save() {}
  return { load, save, extra: key };
}
",
            ),
        ],
    );
}

/// An edit to a document, a configuration file or a script applies in place
/// like an edit to source: only that file is resolved, and the store matches a
/// cold build. Such a file used to force the whole repository through the
/// resolver because its language was not on the delta path's list.
#[test]
fn an_edit_to_a_document_or_configuration_file_stays_on_the_delta_path() {
    let root = scratch("delta-data-languages");
    write_fixture(&root.join("src"), 6);
    let files: [(&str, &str, &str); 8] = [
        (
            "README.md",
            "# Title\n\nSee [guide](docs/guide.md).\n",
            "\n## Added\n\n`leaf_1` and [src](src/mod_1.py)\n",
        ),
        ("docs/guide.md", "# Guide\n\nText.\n", "\nMore.\n"),
        ("data/table.json", "{\"alpha\": 1}\n", "\n"),
        ("deploy.yaml", "name: demo\n", "added: leaf_1\n"),
        (
            "settings.toml",
            "[demo]\nname = \"demo\"\n",
            "extra = \"leaf_2\"\n",
        ),
        (
            "schema.sql",
            "CREATE TABLE a (id INTEGER);\n",
            "-- one table\nCREATE INDEX a_id ON a (id);\n",
        ),
        ("site.css", ".a { color: red; }\n", ".b { color: blue; }\n"),
        (
            "run.sh",
            "#!/bin/sh\nstart() { echo hi; }\nstart\n",
            "stop() { start; }\nstop\n",
        ),
    ];
    for (path, text, _) in &files {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }
    let cold = build_json(&root);
    assert_eq!(cold["delta_index_used"].as_bool(), Some(false));
    for (path, text, added) in &files {
        std::fs::write(root.join(path), format!("{text}{added}")).unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(true),
            "{path}: {out}"
        );
        assert_eq!(out["files_resolved"].as_u64(), Some(1), "{path}: {out}");
    }
    assert_full_build_and_query_parity_with_cold(&root, "delta-data-languages");
    let _ = std::fs::remove_dir_all(&root);
}

/// A script table makes a manifest an entry point of its subsystem. Adding or
/// removing one reaches the stored row though the edit is applied in place and
/// changes no symbol: the wiring the payload keeps does not list that kind.
#[test]
fn a_script_table_in_a_manifest_moves_its_entry_point_flag_on_the_delta_path() {
    let root = scratch("delta-entry-point");
    write_fixture(&root.join("src"), 3);
    let plain = "[project]\nname = \"demo\"\nversion = \"1.0\"\n";
    let scripted = format!("{plain}\n[project.scripts]\ndemo = \"src.hub:hub\"\n");
    let manifest = root.join("pyproject.toml");
    let entry_points = |root: &std::path::Path| -> Vec<String> {
        let conn = rusqlite::Connection::open(db_path(root)).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT p.path FROM generation_file_subsystems s
                   JOIN paths p ON p.id = s.file_id
                  WHERE s.is_entry_point = 1
                    AND s.generation_id = (SELECT MAX(id) FROM generations)
                  ORDER BY p.path",
            )
            .unwrap();
        let rows = stmt.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    };
    std::fs::write(&manifest, plain).unwrap();
    build_json(&root);
    let without = entry_points(&root);
    for (text, listed) in [(scripted.as_str(), true), (plain, false)] {
        std::fs::write(&manifest, text).unwrap();
        let out = build_json(&root);
        assert_eq!(out["delta_index_used"].as_bool(), Some(true), "{out}");
        let now = entry_points(&root);
        assert_eq!(now.contains(&"pyproject.toml".to_string()), listed);
        if !listed {
            assert_eq!(now, without);
        }
        assert_full_build_and_query_parity_with_cold(&root, "delta-entry-point");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// Text that only moves inside a Rust file is no news to the files that read
/// its declarations, its re-exports or its impls. Each reader used to resolve
/// again, because the byte offsets of the file's scopes were part of what it
/// had read. An edit that changes what a reader is told still reaches it.
#[test]
fn an_edit_that_moves_rust_items_resolves_the_edited_file_alone() {
    let root = scratch("rust-moved-items");
    let body = |vis: &str, attr: &str| {
        format!(
            "pub struct Thing {{ pub n: u32 }}\n\npub mod nested {{\n    pub use super::super::deep::deepest;\n    pub fn inside() -> u32 {{ 1 }}\n}}\n\n{attr}pub(crate) use crate::deep::deepest as lifted;\n\nimpl Thing {{\n    pub fn new() -> Self {{ Thing {{ n: helper() }} }}\n    {vis}fn grow(&self) -> u32 {{ self.n }}\n}}\n\npub fn helper() -> u32 {{ 2 }}\n"
        )
    };
    let mut files = vec![
        (
            "Cargo.toml".to_string(),
            "[package]\nname = \"moved\"\nversion = \"0.1.0\"\nedition = \"2021\"\n".to_string(),
        ),
        (
            "src/lib.rs".to_string(),
            "pub mod core_items;\npub mod deep;\nmod r0;\nmod r1;\nmod r2;\nmod r3;\n".to_string(),
        ),
        (
            "src/deep.rs".to_string(),
            "pub fn deepest() -> u32 { 3 }\n".to_string(),
        ),
        ("src/core_items.rs".to_string(), body("pub ", "")),
    ];
    for index in 0..4 {
        files.push((
            format!("src/r{index}.rs"),
            format!("use crate::core_items::{{helper, lifted, nested, Thing}};\n\npub fn go{index}() -> u32 {{\n    let thing = Thing::new();\n    thing.grow() + helper() + lifted() + nested::inside() + nested::deepest()\n}}\n"),
        ));
    }
    for (path, text) in &files {
        let full = root.join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, text).unwrap();
    }
    build(&root);
    let edited = root.join("src/core_items.rs");
    let grown =
        body("pub ", "").replace("Thing { n: helper() }", "Thing { n: helper() + helper() }");
    for (what, text, delta, alone) in [
        (
            "a comment above everything",
            format!("// a longer first line\n{}", body("pub ", "")),
            true,
            true,
        ),
        (
            "a comment between items",
            body("pub ", "").replace("\nimpl Thing", "\n// what a thing does\nimpl Thing"),
            true,
            true,
        ),
        ("a longer body", grown, true, true),
        (
            "a private item more",
            format!("{}\nfn spare() {{}}\n", body("pub ", "")),
            true,
            false,
        ),
        ("a method turns private", body("", ""), false, false),
        (
            "a re-export under a cfg",
            body("pub ", "#[cfg(unix)]\n"),
            false,
            false,
        ),
    ] {
        std::fs::write(&edited, &text).unwrap();
        let out = build_json(&root);
        assert_eq!(
            out["delta_index_used"].as_bool(),
            Some(delta),
            "{what}: {out}"
        );
        assert_eq!(
            out["files_resolved"].as_u64() == Some(1),
            alone,
            "{what}: {out}"
        );
        assert_full_build_and_query_parity_with_cold(&root, "rust-moved-items");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// A crate with a macro that only forwards to `println!`, a caller that passes
/// it `stringify!`, and a glob chain through a file whose one item macro is
/// `thread_local!`. `#![no_std]` and `#![no_implicit_prelude]` in the root
/// decide both: whether the macro is inert, and whether the `thread_local!`
/// file publishes through the glob.
fn write_prelude_crate(root: &std::path::Path, root_attrs: &str) {
    let src = root.join("src");
    std::fs::create_dir_all(src.join("p")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::write(
        src.join("lib.rs"),
        format!(
            "{root_attrs}macro_rules! say {{\n    ($($t:tt)*) => {{ println!($($t)*) }};\n}}\n\
             mod elsewhere;\nmod p;\nmod tl;\nmod user;\n\n\
             pub fn entry() -> u32 {{\n    user::f() + u32::from(p::user())\n}}\n"
        ),
    )
    .unwrap();
    std::fs::write(
        src.join("tl.rs"),
        "use std::cell::Cell;\n\nthread_local! {\n    static COUNTER: Cell<u32> = Cell::new(0);\n}\n\n\
         pub fn helper() -> u32 {\n    COUNTER.with(|c| c.get())\n}\n\n\
         pub fn other_helper() -> u32 {\n    2\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("user.rs"),
        "use crate::tl::*;\n\npub fn f() -> u32 {\n    helper() + g()\n}\n\n\
         fn g() -> u32 {\n    say!(\"x {}\", stringify!(y));\n    local() + other_helper()\n}\n\n\
         fn local() -> u32 {\n    3\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("elsewhere.rs"),
        "pub fn from_a() -> u8 {\n    7\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("p.rs"),
        "mod a;\nmod user;\npub(crate) use self::a::*;\npub(crate) use self::user::*;\n",
    )
    .unwrap();
    std::fs::write(
        src.join("p/a.rs"),
        "use std::cell::Cell;\nthread_local! {\n    static DEPTH: Cell<u8> = const { Cell::new(0) };\n}\n\
         pub(crate) fn from_a() -> u8 {\n    DEPTH.with(|d| d.get())\n}\n",
    )
    .unwrap();
    std::fs::write(
        src.join("p/user.rs"),
        "use super::*;\npub(crate) fn user() -> u8 {\n    from_a()\n}\n",
    )
    .unwrap();
}

/// `#![no_std]` and `#![no_implicit_prelude]` are one line in the crate root
/// and change what a bare `stringify!` or `thread_local!` means in every other
/// file of the crate. An incremental build that re-resolves only the root keeps
/// the edges the old prelude allowed, or lacks the ones the new prelude allows.
#[test]
fn an_edit_of_the_crate_prelude_attributes_reaches_every_file_of_the_crate() {
    let inert = "src/user.rs::g>src/user.rs::local:Calls";
    let chained = "src/p/user.rs::user>src/p/a.rs::from_a:Calls";
    let has =
        |root: &std::path::Path, edge: &str| graph(root).iter().any(|row| row.starts_with(edge));
    for (label, attr) in [
        ("no-std", "#![no_std]\n"),
        ("no-prelude", "#![no_implicit_prelude]\n"),
        (
            "cfg-no-std",
            "#![cfg_attr(not(feature = \"std\"), no_std)]\n",
        ),
    ] {
        // Gaining the attribute.
        let root = scratch(&format!("prelude-gain-{label}"));
        write_prelude_crate(&root, "");
        build(&root);
        assert!(
            has(&root, inert),
            "{label}: the inert macro leaves `g` readable: {:?}",
            graph(&root)
        );
        assert!(
            has(&root, chained),
            "{label}: the glob chain binds: {:?}",
            graph(&root)
        );
        write_prelude_crate(&root, attr);
        let out = build_json(&root);
        assert_ne!(
            out["unchanged"].as_bool(),
            Some(true),
            "{label}: the root changed: {out}"
        );
        assert!(
            !has(&root, chained),
            "{label}: no std prelude, no `thread_local!`: {:?}",
            graph(&root)
        );
        assert_matches_cold(&root);
        let _ = std::fs::remove_dir_all(&root);

        // Losing it.
        let root = scratch(&format!("prelude-lose-{label}"));
        write_prelude_crate(&root, attr);
        build(&root);
        assert!(!has(&root, chained), "{label}: {:?}", graph(&root));
        write_prelude_crate(&root, "");
        build(&root);
        assert!(has(&root, inert), "{label}: {:?}", graph(&root));
        assert!(has(&root, chained), "{label}: {:?}", graph(&root));
        assert_matches_cold(&root);
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// A `thread_local!` publishes its statics through a glob only from the file
/// root. Moving one there from an inline module changes no name the file
/// records, and still puts a namesake in front of every reader of the glob.
#[test]
fn a_thread_local_moved_to_the_file_root_reaches_the_readers_of_its_glob() {
    let nested = "use std::cell::Cell;\nmod inner {\n    use std::cell::Cell;\n    thread_local! {\n        \
                  pub(crate) static LIMIT: Cell<u8> = const { Cell::new(0) };\n    }\n}\n\
                  pub(crate) fn from_a() -> u8 {\n    1\n}\n";
    let at_root = "use std::cell::Cell;\nthread_local! {\n    \
                   pub(crate) static LIMIT: Cell<u8> = const { Cell::new(0) };\n}\n\
                   mod inner {\n    use std::cell::Cell;\n}\n\
                   pub(crate) fn from_a() -> u8 {\n    1\n}\n";
    let limit = "src/p/user.rs::user>src/p/b.rs::LIMIT:References";
    let has = |root: &std::path::Path| graph(root).iter().any(|row| row.starts_with(limit));
    let root = scratch("thread-local-root");
    write_prelude_crate(&root, "");
    let p = root.join("src/p");
    std::fs::write(
        root.join("src/p.rs"),
        "mod a;\nmod b;\nmod user;\npub(crate) use self::a::*;\npub(crate) use self::b::*;\n\
         pub(crate) use self::user::*;\n",
    )
    .unwrap();
    std::fs::write(
        p.join("b.rs"),
        "pub(crate) const LIMIT: u8 = 3;\npub(crate) fn from_b() -> u8 {\n    2\n}\n",
    )
    .unwrap();
    std::fs::write(
        p.join("user.rs"),
        "use super::*;\npub(crate) fn user() -> u8 {\n    from_a() + from_b() + LIMIT\n}\n",
    )
    .unwrap();
    std::fs::write(p.join("a.rs"), nested).unwrap();
    build(&root);
    assert!(has(&root), "`LIMIT` is `b`'s alone: {:?}", graph(&root));

    std::fs::write(p.join("a.rs"), at_root).unwrap();
    build(&root);
    assert!(!has(&root), "`a` now holds a namesake: {:?}", graph(&root));
    assert_matches_cold(&root);

    std::fs::write(p.join("a.rs"), nested).unwrap();
    build(&root);
    assert!(has(&root), "and no longer does: {:?}", graph(&root));
    assert_matches_cold(&root);

    let _ = std::fs::remove_dir_all(&root);
}
