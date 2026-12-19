//! What `--version` says, and what `--json` promises on every exit.
//!
//! These are the two surfaces a *program* reads rather than a person: the
//! Python seam parses the version line to decide which kernel binary to run,
//! and every `--json` caller reads one line off stdout and parses it. Both were
//! stated only by convention, and both had a path that broke the convention —
//! a version line with two different numbers called "schema", and a `--json`
//! failure that printed nothing at all to stdout.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn devmap() -> String {
    env!("CARGO_BIN_EXE_devmap").to_string()
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(devmap())
        .args(args)
        .current_dir(root)
        .output()
        .unwrap_or_else(|error| panic!("devmap {args:?}: {error}"))
}

fn fixture(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "devmap-json-contract-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// Exactly one line of valid JSON on stdout, and nothing else there.
fn one_json_line(output: &Output, what: &str) -> serde_json::Value {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "{what}: --json must print exactly one line on stdout, got {} \
         line(s):\n{stdout}\n--- stderr ---\n{}",
        lines.len(),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_str(lines[0]).unwrap_or_else(|error| {
        panic!("{what}: stdout line is not JSON ({error}): {}", lines[0]);
    })
}

/// The version line names both numbers called "schema", and says which is which.
///
/// K3 put the store schema in the version line because the package version
/// (`0.1.0` on every build ever made) cannot tell a caller whether the binary
/// can open the store in hand. That left `devmap 0.1.0 (schema 13)` beside a
/// `code_graph.json` whose first field reads `"schema_version": 2` — two
/// different numbers, one word, and no way to tell which was meant without
/// reading the source.
#[test]
fn the_version_line_names_both_schemas_and_says_which_is_which() {
    let root = fixture("version");
    let output = run(&root, &["--version"]);
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();

    assert!(
        text.contains("store schema"),
        "the store schema must be named as such: {text:?}"
    );
    assert!(
        text.contains("code graph schema"),
        "the artifact schema must be named as such: {text:?}"
    );
    assert!(
        text.contains(&format!(
            "store schema {}",
            devmap_store::CURRENT_SCHEMA_VERSION
        )),
        "the store number must be the one this binary writes: {text:?}"
    );
    assert!(
        text.contains(&format!(
            "code graph schema {}",
            devmap_query::CODE_GRAPH_SCHEMA_VERSION
        )),
        "the artifact number must be the one this binary writes: {text:?}"
    );

    // Readers that split this line on the first occurrence of "schema" and
    // take the first integer after it (GitPulse's `scrape_schema`) must keep
    // reading the *store* schema, so the store number has to stay first. Reproduced here rather than described, because a rewording
    // that breaks it is silent on the Rust side.
    let tail = text.split("schema").nth(1).expect("a schema is named");
    let first_number: String = tail
        .chars()
        .map(|c| if c.is_ascii_digit() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .next()
        .expect("a number follows")
        .to_string();
    assert_eq!(
        first_number.parse::<i32>().unwrap(),
        devmap_store::CURRENT_SCHEMA_VERSION,
        "the Python health probe reads the first number after the first \
         'schema' and must still get the store version: {text:?}"
    );
}

/// The version line names the extraction schema this binary writes.
///
/// GitPulse's schema parity check judges the `devmap` on `PATH` by its
/// `--version` line alone. Without `extract schema N` there it reported the
/// binary as unverifiable for the extraction schema, because nothing else a
/// caller can see says which extractor a build carries. The parity check reads
/// `/extract schema (\d+)/`, so the phrase is asserted verbatim, with this
/// binary's own constant, and after the store schema so the first-`schema`
/// parsers above keep reading the store number.
#[test]
fn the_version_line_names_the_extraction_schema() {
    let root = fixture("version-extract");
    let output = run(&root, &["--version"]);
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();

    let phrase = format!(
        "extract schema {}",
        devmap_extract::cache::EXTRACTION_SCHEMA_VERSION
    );
    let at = text
        .find(&phrase)
        .unwrap_or_else(|| panic!("the extraction schema must be named as {phrase:?}: {text:?}"));
    let store = text
        .find("store schema")
        .unwrap_or_else(|| panic!("the store schema must be named: {text:?}"));
    assert!(
        store < at,
        "the store schema must stay first, before the extraction schema: {text:?}"
    );
}

/// The version line names the resolution reuse epoch this binary carries.
///
/// Cross-app parity checks judge an installed `devmap` by its `--version` line
/// alone, and the epoch is what decides whether a store built by an older
/// binary reuses its resolved edges. The number must be this binary's own
/// `RESOLUTION_REUSE_EPOCH`, sit after the extraction schema (so the
/// first-`schema` parsers keep reading the store number and the
/// `extract schema N` readers still find a standalone token), and before the
/// build identifier.
#[test]
fn the_version_line_names_the_resolution_reuse_epoch() {
    let root = fixture("version-epoch");
    let output = run(&root, &["--version"]);
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();

    assert!(
        devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH
            .parse::<u32>()
            .is_ok(),
        "GitPulse's parity parser reads \\d+, so the epoch must be a plain unsigned integer"
    );
    let phrase = format!(
        "resolution reuse epoch {}",
        devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH
    );
    let at = text
        .find(&phrase)
        .unwrap_or_else(|| panic!("the epoch must be named as {phrase:?}: {text:?}"));
    let extract = text
        .find("extract schema")
        .unwrap_or_else(|| panic!("the extraction schema must be named: {text:?}"));
    let build = text
        .find(", build ")
        .unwrap_or_else(|| panic!("the build identifier must be named: {text:?}"));
    assert!(
        extract < at && at < build,
        "the epoch goes after the extraction schema and before the build id: {text:?}"
    );
    assert!(
        text[at + phrase.len()..].starts_with(", build "),
        "the epoch number must stand alone, ended by a comma: {text:?}"
    );
}

/// The version line names the stacked-worktree lease format this binary reads
/// and writes.
///
/// GitPulse's schema parity check judges the `devmap` on `PATH` by its
/// `--version` line alone and reads `/stack lease format (\d+)/` (standalone,
/// ended by `,`). Without the phrase it reported every installed build as
/// unverifiable for the lease format. The number must be this binary's own
/// `STACK_FORMAT_VERSION`, named exactly once, after the extraction schema (so
/// the first-`schema` parsers keep reading the store number) and before the
/// resolution reuse epoch (which must stay immediately before the build id).
#[test]
fn the_version_line_names_the_stack_lease_format() {
    let root = fixture("version-stack-lease");
    let output = run(&root, &["--version"]);
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();

    let phrase = format!("stack lease format {}", devmap_query::STACK_FORMAT_VERSION);
    let at = text
        .find(&phrase)
        .unwrap_or_else(|| panic!("the lease format must be named as {phrase:?}: {text:?}"));
    assert_eq!(
        text.matches("stack lease format").count(),
        1,
        "the lease format must be named once, or a parity reader sees two answers: {text:?}"
    );
    assert!(
        text[at + phrase.len()..].starts_with(", "),
        "the lease format number must stand alone, ended by a comma: {text:?}"
    );
    let extract = text
        .find("extract schema")
        .unwrap_or_else(|| panic!("the extraction schema must be named: {text:?}"));
    let epoch = text
        .find("resolution reuse epoch")
        .unwrap_or_else(|| panic!("the resolution reuse epoch must be named: {text:?}"));
    assert!(
        extract < at && at < epoch,
        "the lease format goes after the extraction schema and before the epoch: {text:?}"
    );
}

/// The no-op build carries `timings` like every other build result.
///
/// The unchanged early return is the most frequent build in the system — a
/// watcher hits it on almost every tick — and it was the one build shape with
/// no `timings` key at all, so the build a profiler most wants to see was the
/// one it could not. It is not an empty truth either: the path hashes every
/// file in the tree to prove nothing changed, and runs the reclaim decision.
#[test]
fn the_unchanged_build_reports_its_timings() {
    let root = fixture("timings");
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();

    let cold = one_json_line(&run(&root, &["--json", "build", "."]), "cold build");
    assert!(
        cold["timings"]["total_seconds"].is_number(),
        "precondition: a cold build reports timings: {cold}"
    );

    let warm = one_json_line(&run(&root, &["--json", "build", "."]), "unchanged build");
    assert_eq!(warm["unchanged"], true, "{warm}");
    let stages = warm["timings"]["stages"]
        .as_array()
        .unwrap_or_else(|| panic!("the unchanged build must carry timings: {warm}"));
    assert!(
        !stages.is_empty(),
        "an empty stage list is the same silence with a key on it: {warm}"
    );
    assert!(
        warm["timings"]["total_seconds"].as_f64().unwrap_or(-1.0) >= 0.0,
        "{warm}"
    );
    // The reclaim runs on this path and is a timed stage, so it must appear:
    // its absence is how "the warm path costs nothing" went unmeasured. Looked
    // for at any nesting, because `timed` records a sub-stage under whichever
    // stage is open when it runs.
    fn names_a_stage(stages: &[serde_json::Value], wanted: &str) -> bool {
        stages.iter().any(|stage| {
            stage["stage"] == wanted
                || stage["sub"]
                    .as_array()
                    .is_some_and(|nested| names_a_stage(nested, wanted))
        })
    }
    assert!(
        names_a_stage(stages, "persist:vacuum"),
        "the warm path's reclaim is a timed stage: {warm}"
    );
}

/// Every numeric argument that reaches the engine is bounded at the boundary.
///
/// S-1 follow-up. `validate_request` refuses each of these over the IPC
/// transport; argv reached `StoreQueryEngine` unchecked, and the failures are
/// silent rather than loud — `--min-confidence nan` makes every `>=` in the
/// edge filter false, so the answer is an empty edge list that reads exactly
/// like "this symbol has no callers".
#[test]
fn out_of_range_numeric_arguments_are_refused_with_one_json_line() {
    let root = fixture("limits");
    std::fs::write(
        root.join("a.py"),
        "def helper():\n    return 1\n\ndef main():\n    return helper()\n",
    )
    .unwrap();
    run(&root, &["build", "."]);

    let cases: Vec<(&str, Vec<&str>, &str)> = vec![
        (
            "nan confidence",
            vec!["--json", "deps", "helper", "--min-confidence", "nan"],
            "min-confidence",
        ),
        (
            "negative confidence",
            vec!["--json", "deps", "helper", "--min-confidence=-1"],
            "min-confidence",
        ),
        (
            "confidence above one",
            vec!["--json", "deps", "helper", "--min-confidence", "2"],
            "min-confidence",
        ),
        (
            "infinite confidence",
            vec!["--json", "deps", "helper", "--min-confidence", "inf"],
            "min-confidence",
        ),
        (
            "zero budget",
            vec!["--json", "search", "helper", "--budget", "0"],
            "budget",
        ),
        (
            "budget past the ceiling",
            vec!["--json", "search", "helper", "--budget", "100001"],
            "budget",
        ),
        (
            "zero depth",
            vec!["--json", "impact", "helper", "--depth", "0"],
            "depth",
        ),
        (
            "huge depth",
            vec![
                "--json",
                "impact",
                "helper",
                "--depth",
                "18446744073709551615",
            ],
            "depth",
        ),
        (
            "zero explore limit",
            vec!["--json", "explore", "helper", "--limit", "0"],
            "limit",
        ),
        (
            "zero history window",
            vec!["--json", "history", "--last", "0"],
            "last",
        ),
    ];

    for (label, args, expected) in cases {
        let output = run(&root, &args);
        assert!(
            !output.status.success(),
            "{label}: an out-of-range argument must fail, not be clamped: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let payload = one_json_line(&output, label);
        let message = payload["error"].as_str().unwrap_or_default();
        assert!(
            message.contains(expected),
            "{label}: the error must name the argument it is about, got {message:?}"
        );
    }

    // The positive control: the boundary values themselves are accepted, or the
    // fix is "refuse everything" wearing the same test result.
    for (label, args) in [
        (
            "confidence 0",
            vec!["--json", "deps", "helper", "--min-confidence", "0"],
        ),
        (
            "confidence 1",
            vec!["--json", "deps", "helper", "--min-confidence", "1"],
        ),
        (
            "budget 1",
            vec!["--json", "search", "helper", "--budget", "1"],
        ),
        (
            "budget at the ceiling",
            vec!["--json", "search", "helper", "--budget", "100000"],
        ),
        (
            "depth 1",
            vec!["--json", "impact", "helper", "--depth", "1"],
        ),
        (
            "depth at the ceiling",
            vec!["--json", "impact", "helper", "--depth", "64"],
        ),
    ] {
        let output = run(&root, &args);
        assert!(
            output.status.success(),
            "{label}: a boundary value must be accepted: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        one_json_line(&output, label);
    }
}

/// `--json` prints one line of JSON on stdout on the failing paths too.
///
/// Missing store, wrong schema, a bad target, an unreadable file: each is a
/// case a caller has to handle, and each used to leave stdout *empty* with a
/// human sentence on stderr. A caller reading one line and parsing it saw an
/// empty string and could not tell a failure from a command that answered
/// nothing.
#[test]
fn every_json_exit_path_prints_one_json_line_and_nothing_else() {
    let root = fixture("exits");
    std::fs::write(root.join("a.py"), "def helper():\n    return 1\n").unwrap();

    // No store yet: an answer, not an error — and one line of it.
    let missing = run(&root, &["--json", "status"]);
    let payload = one_json_line(&missing, "status with no store");
    assert_eq!(payload["is_fresh"], false);
    assert!(payload["degraded_reason"]
        .as_str()
        .unwrap_or_default()
        .contains("no devmap store"));

    // A store this binary cannot read: `user_version = 2` is the *Python*
    // engine's schema, the one shape the kernel is guaranteed to refuse.
    let foreign = root.join("foreign.sqlite");
    {
        let conn = rusqlite::Connection::open(&foreign).unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
    }
    let wrong_schema = run(&root, &["--db", "foreign.sqlite", "--json", "status"]);
    let payload = one_json_line(&wrong_schema, "status against a foreign schema");
    assert_eq!(payload["schema_outdated"], true, "{payload}");

    // Queries against a store that was never built must fail loudly, in JSON.
    for (label, args) in [
        ("search with no store", vec!["--json", "search", "helper"]),
        ("dead with no store", vec!["--json", "dead"]),
        (
            "manifest with no generation",
            vec!["--json", "manifest", "."],
        ),
    ] {
        let output = run(&root, &args);
        assert!(
            !output.status.success(),
            "{label}: querying a store that does not exist must fail"
        );
        let payload = one_json_line(&output, label);
        assert!(
            payload["error"].as_str().is_some_and(|m| !m.is_empty()),
            "{label}: the failure must carry a message: {payload}"
        );
    }

    // And a real failure after the store exists: `preview` against a file it
    // cannot read.
    run(&root, &["build", "."]);
    let unreadable = run(
        &root,
        &[
            "--json",
            "preview",
            "--file",
            "a.py",
            "--content",
            "no-such-file.py",
        ],
    );
    assert!(!unreadable.status.success());
    let payload = one_json_line(&unreadable, "preview of an unreadable file");
    assert!(
        payload["error"]
            .as_str()
            .unwrap_or_default()
            .contains("no-such-file.py"),
        "the failure must name the file: {payload}"
    );
}

/// K-A6: an empty store is not a fresh one.
///
/// `is_fresh` was `pending_count == 0` in both the CLI and the daemon, so the
/// file a crashed `devmap build` leaves behind — a migrated store with no
/// generation, and therefore nothing queued — reported `is_fresh: true` to
/// every health check that asked. Nothing to do is not the same as nothing to
/// do it to. `devmap_serve::index_is_fresh` / `freshness_degraded_reason` are
/// the one owner, shared with the daemon's `status`; this pins that the CLI
/// asks them rather than recomputing.
#[test]
fn a_store_with_no_generation_is_not_fresh() {
    let root = fixture("freshness");
    let db = devmap_extract::paths::store_path(&root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    // A real, migrated, empty store: exactly what a build that died before its
    // first commit leaves behind.
    drop(devmap_store::Store::open(&db).unwrap());

    let empty = one_json_line(
        &run(&root, &["--json", "status"]),
        "status of an empty store",
    );
    assert_eq!(
        empty["pending_count"], 0,
        "precondition: an empty store has nothing queued, which is what made \
         `pending_count == 0` read as fresh: {empty}"
    );
    assert_eq!(
        empty["generation_id"],
        serde_json::Value::Null,
        "precondition: no generation has been persisted: {empty}"
    );
    assert_eq!(
        empty["is_fresh"], false,
        "a store with no generation cannot answer anything, let alone freshly: {empty}"
    );
    assert!(
        empty["degraded_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("holds no generation"),
        "and must say why: {empty}"
    );

    // Positive control: once a generation exists and nothing is queued, fresh.
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    run(&root, &["build", "."]);
    let built = one_json_line(&run(&root, &["--json", "status"]), "status after a build");
    assert_eq!(built["is_fresh"], true, "{built}");
    assert_eq!(
        built["degraded_reason"],
        serde_json::Value::Null,
        "a healthy repository must keep reporting clean: {built}"
    );
}

/// `doctor --json` is the host verify surface: schema numbers, grammar count,
/// store path — never scraped from `--version` prose.
#[test]
fn doctor_json_names_schemas_grammar_count_and_store_path() {
    let root = fixture("doctor");
    let output = run(&root, &["--json", "doctor"]);
    assert!(
        output.status.success(),
        "doctor must succeed without a store: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let payload = one_json_line(&output, "doctor with no store");

    assert_eq!(
        payload["schema_version"],
        serde_json::Value::Null,
        "no store yet: {payload}"
    );
    assert_eq!(
        payload["expected_schema_version"],
        serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
        "{payload}"
    );
    assert_eq!(
        payload["code_graph_schema_version"],
        serde_json::json!(devmap_query::CODE_GRAPH_SCHEMA_VERSION),
        "{payload}"
    );
    assert_eq!(
        payload["extraction_schema_version"],
        serde_json::json!(devmap_extract::cache::EXTRACTION_SCHEMA_VERSION),
        "{payload}"
    );
    assert_eq!(
        payload["resolution_reuse_epoch"],
        serde_json::json!(devmap_resolve::resolver::RESOLUTION_REUSE_EPOCH),
        "{payload}"
    );
    assert_eq!(
        payload["stack_lease_format"],
        serde_json::json!(devmap_query::stacked::STACK_FORMAT_VERSION),
        "{payload}"
    );
    assert_eq!(
        payload["csr_graph_version"],
        serde_json::json!(devmap_store::csr::DC_GRAPH_VERSION),
        "{payload}"
    );
    assert_eq!(
        payload["dc_store"],
        serde_json::json!(dc_store::SCHEMA_VERSION),
        "{payload}"
    );
    assert_eq!(
        payload["workbench_schema"],
        serde_json::json!(dc_store::workbench::WORKBENCH_SCHEMA),
        "{payload}"
    );
    let grammar_count = payload["linked_grammar_count"]
        .as_u64()
        .unwrap_or_else(|| panic!("linked_grammar_count must be a number: {payload}"));
    assert_eq!(
        grammar_count,
        devmap_extract::linked_grammar_count() as u64,
        "doctor must report the same count the extractor exports: {payload}"
    );
    assert!(
        grammar_count >= 30,
        "this binary links dozens of grammars: {payload}"
    );
    // The git the kernels run, and its version, which decides whether a
    // partial clone can be read (ft-ff2153d9, D9).
    let installed = std::process::Command::new("git")
        .arg("version")
        .output()
        .expect("git version");
    let installed = dc_proc_version(&String::from_utf8_lossy(&installed.stdout));
    assert_eq!(
        payload["git"]["version"],
        serde_json::json!(installed),
        "{payload}"
    );
    assert!(payload["git"]["path"].is_string(), "{payload}");
    assert!(
        payload["git"]["honors_no_lazy_fetch"].is_boolean(),
        "{payload}"
    );
    let store_path = payload["store_path"]
        .as_str()
        .unwrap_or_else(|| panic!("store_path must be a string: {payload}"));
    assert!(
        store_path.contains("devmap.sqlite"),
        "store_path must name the sqlite file: {payload}"
    );
    assert_eq!(
        payload["version"],
        serde_json::json!(env!("CARGO_PKG_VERSION")),
        "{payload}"
    );

    // After a build, schema_version is the one on disk.
    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    run(&root, &["build", "."]);
    let after = one_json_line(&run(&root, &["doctor", "--json"]), "doctor after build");
    assert_eq!(
        after["schema_version"],
        serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
        "{after}"
    );
}

/// Host integrations must decide compatibility from fields, without parsing a
/// diagnostic sentence or optimistically opening a store from a newer kernel.
#[test]
fn status_exposes_a_versioned_reader_contract_and_distinguishes_schema_directions() {
    let root = fixture("host-reader-contract");

    let missing = one_json_line(&run(&root, &["--json", "status"]), "missing status");
    assert_eq!(
        missing["host_contract_version"],
        devmap_query::contract::HOST_CONTRACT_VERSION,
        "{missing}"
    );
    assert!(
        missing["source_freshness"].is_object() && missing["source_freshness"]["fresh"].is_null(),
        "status must emit 4-field SourceFreshness object: {missing}"
    );
    assert_eq!(missing["schema_relation"], "missing", "{missing}");
    assert_eq!(missing["reader_ready"], false, "{missing}");
    assert_eq!(missing["query_ready"], false, "{missing}");
    assert!(missing["binary_version"].as_str().is_some(), "{missing}");
    for capability in [
        "status", "search", "explore", "impact", "trace", "affected", "html",
    ] {
        assert_eq!(
            missing["capabilities"][capability], true,
            "{capability}: {missing}"
        );
    }

    let future = root.join("future.sqlite");
    {
        let conn = rusqlite::Connection::open(&future).unwrap();
        conn.pragma_update(
            None,
            "user_version",
            devmap_store::CURRENT_SCHEMA_VERSION + 1,
        )
        .unwrap();
    }
    let future_status = one_json_line(
        &run(&root, &["--db", "future.sqlite", "--json", "status"]),
        "future status",
    );
    assert_eq!(future_status["schema_relation"], "newer", "{future_status}");
    assert_eq!(future_status["reader_ready"], false, "{future_status}");
    assert_eq!(future_status["query_ready"], false, "{future_status}");
    assert!(
        !future_status["degraded_reason"]
            .as_str()
            .unwrap_or_default()
            .contains("run `devmap build` to migrate"),
        "an older binary cannot migrate a newer store: {future_status}"
    );

    std::fs::write(root.join("a.py"), "def a():\n    return 1\n").unwrap();
    run(&root, &["build", "."]);
    let ready = one_json_line(&run(&root, &["--json", "status"]), "ready status");
    assert_eq!(ready["schema_relation"], "current", "{ready}");
    assert_eq!(ready["reader_ready"], true, "{ready}");
    assert_eq!(ready["query_ready"], true, "{ready}");
}

/// `git version 2.54.0 (Apple Git-157)` -> `2.54.0`, the form doctor reports.
fn dc_proc_version(line: &str) -> String {
    let number = line
        .trim()
        .strip_prefix("git version ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_default();
    let mut parts: Vec<&str> = number.split('.').take(3).collect();
    while parts.len() < 3 {
        parts.push("0");
    }
    parts
        .iter()
        .map(|p| {
            p.parse::<u32>()
                .map(|n| n.to_string())
                .unwrap_or_else(|_| "0".into())
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// Core subcommands and their flags carry help text in `--help` output.
#[test]
fn core_subcommands_and_flags_carry_help_text() {
    let root = fixture("help-text");
    let top = run(&root, &["--help"]);
    assert!(top.status.success(), "top-level --help must exit 0");
    let top_text = String::from_utf8_lossy(&top.stdout);
    for sub in ["search", "deps", "impact", "trace", "repair", "snapshots"] {
        let line = top_text
            .lines()
            .find(|line| {
                let trimmed = line.trim_start();
                trimmed.starts_with(sub) && trimmed[sub.len()..].starts_with(char::is_whitespace)
            })
            .unwrap_or_else(|| panic!("subcommand {sub:?} missing from --help:\n{top_text}"));
        let desc = line.trim_start()[sub.len()..].trim();
        assert!(
            !desc.is_empty(),
            "subcommand {sub:?} has no description in --help: {line:?}"
        );
    }

    let flag_checks: &[(&str, &[&str])] = &[
        ("search", &["<QUERY>", "--budget"]),
        ("deps", &["<FILE>", "--budget", "--min-confidence"]),
        ("impact", &["<TARGET>", "--budget", "--depth"]),
        ("trace", &["<FROM>", "[TO]", "--budget", "--depth"]),
        ("repair", &["--fts"]),
        ("snapshots", &["[FILE]", "--budget"]),
    ];
    for (sub, needles) in flag_checks {
        let out = run(&root, &[sub, "--help"]);
        assert!(out.status.success(), "{sub} --help must exit 0");
        let text = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = text.lines().collect();
        for needle in *needles {
            let idx = lines
                .iter()
                .position(|line| !line.starts_with("Usage:") && line.contains(needle))
                .unwrap_or_else(|| panic!("{sub} --help missing {needle}:\n{text}"));
            let line = lines[idx];
            let after = line
                .split_once(needle)
                .map(|(_, rest)| rest.trim())
                .unwrap_or("");
            let next_desc = lines.get(idx + 1).map(|l| l.trim()).filter(|l| {
                !l.is_empty() && !l.starts_with('-') && !l.starts_with('<') && !l.starts_with('[')
            });
            assert!(
                !after.is_empty() || next_desc.is_some(),
                "{sub} --help flag {needle} has no description on line: {line:?}"
            );
        }
    }
}

/// Clap parse errors honor `--json` (one JSON line on stdout, preserved exit
/// code) while ignoring `--json` after `--` or as an option value, and keeping
/// `--help`/`--version` (exit 0) and `hook` (exit 1) unchanged.
#[test]
fn clap_parse_errors_honor_json_contract_and_preserve_exit_codes() {
    let root = fixture("clap-json-errors");

    let missing_arg = run(&root, &["--json", "search"]);
    assert_eq!(missing_arg.status.code(), Some(2));
    let payload = one_json_line(&missing_arg, "--json search missing query");
    assert!(
        payload["error"].as_str().is_some_and(|s| !s.is_empty()),
        "{payload}"
    );

    let unknown_flag = run(&root, &["search", "--definitely-not-a-flag", "--json"]);
    assert_eq!(unknown_flag.status.code(), Some(2));
    let payload = one_json_line(&unknown_flag, "unknown flag with --json");
    assert!(
        payload["error"].as_str().is_some_and(|s| !s.is_empty()),
        "{payload}"
    );

    // `--json` after `--` must not be treated as the `--json` flag.
    let after_terminator = run(&root, &["--definitely-not-a-flag", "--", "--json"]);
    assert_eq!(after_terminator.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&after_terminator.stdout)
            .trim()
            .is_empty(),
        "stdout must stay empty when --json appears after --: {:?}",
        String::from_utf8_lossy(&after_terminator.stdout)
    );

    // `--json` consumed as the value of `--db` must not trigger JSON output.
    let as_value = run(&root, &["--db", "--json"]);
    assert_eq!(as_value.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&as_value.stdout).trim().is_empty(),
        "stdout must stay empty when --json is an option value: {:?}",
        String::from_utf8_lossy(&as_value.stdout)
    );

    // `--help` and `--version` still exit 0 with plain text.
    let help = run(&root, &["--json", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage:"));
    let version = run(&root, &["--json", "--version"]);
    assert_eq!(version.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&version.stdout).contains("store schema"));

    // `devmap hook` clap errors still exit 1, never 2.
    let hook_err = run(&root, &["hook", "--definitely-not-a-flag"]);
    assert_eq!(hook_err.status.code(), Some(1));
}

/// Refused `cypher --json` queries print strictly one JSON line on stdout and
/// exit non-zero.
#[test]
fn refused_cypher_json_prints_one_line_and_exits_non_zero() {
    let root = fixture("cypher-refusal");
    std::fs::write(root.join("a.py"), "def alpha():\n    return 1\n").unwrap();
    let build = run(&root, &["build", "."]);
    assert!(build.status.success(), "build failed");

    let out = run(&root, &["--json", "cypher", "DELETE (n)"]);
    assert!(
        !out.status.success(),
        "refused cypher --json must exit non-zero"
    );
    let payload = one_json_line(&out, "refused cypher --json");
    assert_eq!(payload["ok"], serde_json::json!(false), "{payload}");
    assert!(
        payload["error"].as_str().is_some_and(|s| !s.is_empty()),
        "{payload}"
    );
}

/// Non-FTS read commands still open and answer against a store whose only
/// damage is in the FTS shadow tables.
#[test]
fn open_for_read_tolerates_fts_only_damage() {
    use std::io::{Seek, SeekFrom, Write};

    let root = fixture("fts-damaged-read");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let source: String = (0..20)
        .map(|n| format!("def widget_{n}():\n    return {n}\n\n"))
        .collect();
    std::fs::write(root.join("src/widgets.py"), source).unwrap();
    std::fs::write(
        root.join("src/use.py"),
        "from widgets import widget_1\n\n\ndef go():\n    return widget_1()\n",
    )
    .unwrap();
    let db = root.join("devmap.sqlite");
    let build = run(&root, &["--db", db.to_str().unwrap(), "build", "."]);
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Smash the FTS config table page after checkpointing WAL.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        let root_page: i64 = conn
            .query_row(
                "SELECT rootpage FROM sqlite_master WHERE name = 'nodes_fts_config'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        let page_size: i64 = conn
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        drop(conn);
        let mut file = std::fs::OpenOptions::new().write(true).open(&db).unwrap();
        file.seek(SeekFrom::Start(((root_page - 1) * page_size) as u64))
            .unwrap();
        file.write_all(&vec![0xA5u8; page_size as usize]).unwrap();
        file.sync_all().unwrap();
    }
    for ext in ["-wal", "-shm"] {
        let mut side = db.as_os_str().to_os_string();
        side.push(ext);
        let _ = std::fs::remove_file(PathBuf::from(side));
    }

    let deps = run(
        &root,
        &["--db", db.to_str().unwrap(), "--json", "deps", "src/use.py"],
    );
    assert!(
        deps.status.success(),
        "non-FTS read must tolerate FTS damage: stderr={}",
        String::from_utf8_lossy(&deps.stderr)
    );
    let payload = one_json_line(&deps, "deps on FTS-damaged store");
    assert!(payload["items"].is_array(), "{payload}");
}

/// Text renderers surface empty states, stale `source_freshness`, and
/// `walk_incomplete` warnings.
#[test]
fn text_renderers_report_empty_freshness_and_walk_incomplete() {
    let root = fixture("text-warnings");
    std::fs::write(
        root.join("chain.py"),
        "def leaf():\n    return 1\n\ndef mid():\n    return leaf()\n\ndef top():\n    return mid()\n",
    )
    .unwrap();
    let build = run(&root, &["build", "."]);
    assert!(
        build.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build.stderr)
    );

    // Empty search and empty deps emit explicit empty lines rather than blank stdout.
    let empty_search = run(&root, &["search", "nonexistent_symbol_xyz"]);
    assert!(empty_search.status.success());
    let empty_search_text = String::from_utf8_lossy(&empty_search.stdout);
    assert!(
        empty_search_text.contains("(no matches)"),
        "expected empty search message, got: {empty_search_text:?}"
    );

    let empty_deps = run(&root, &["deps", "chain.py::leaf"]);
    assert!(empty_deps.status.success());
    let empty_deps_text = String::from_utf8_lossy(&empty_deps.stdout);
    assert!(
        empty_deps_text.contains("(no edges)"),
        "expected empty deps message, got: {empty_deps_text:?}"
    );

    // Explore with depth 1 on a 2-hop chain reports walk_incomplete in text mode.
    let explore = run(&root, &["explore", "leaf", "--depth", "1"]);
    assert!(explore.status.success());
    let explore_text = String::from_utf8_lossy(&explore.stdout);
    assert!(
        explore_text.contains("stopped at the requested depth 1")
            || explore_text.contains("warning:"),
        "expected depth/walk_incomplete notice in explore output, got:\n{explore_text}"
    );

    // Modify the source file without rebuilding so `source_freshness.fresh` becomes false.
    std::fs::write(
        root.join("chain.py"),
        "def leaf():\n    return 2\n\ndef mid():\n    return leaf()\n\ndef top():\n    return mid()\n",
    )
    .unwrap();

    for args in [
        &["search", "leaf"][..],
        &["deps", "chain.py"][..],
        &["explore", "leaf"][..],
        &["clones"][..],
    ] {
        let out = run(&root, args);
        assert!(
            out.status.success(),
            "devmap {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("warning: index is stale")
                || text.contains("warning: index freshness unverified"),
            "devmap {args:?} must warn about stale/unverified index in text mode:\n{text}"
        );
    }
}

fn json_type_name(value: &serde_json::Value) -> &'static str {
    match value {
        serde_json::Value::String(_) => "string",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
        serde_json::Value::Null => "null",
    }
}

fn allowed_type_names(expected: &serde_json::Value) -> Vec<&str> {
    match expected {
        serde_json::Value::String(s) => {
            assert!(!s.is_empty(), "contract type string must not be empty");
            vec![s.as_str()]
        }
        serde_json::Value::Array(arr) => {
            assert!(!arr.is_empty(), "contract type array must not be empty");
            arr.iter()
                .map(|v| {
                    let s = v.as_str().unwrap_or_else(|| {
                        panic!("contract type array must contain strings, got {v}")
                    });
                    assert!(!s.is_empty(), "contract type array contains empty string");
                    s
                })
                .collect()
        }
        other => panic!("contract type must be a string or string array, got {other}"),
    }
}

fn stdio_contract_problems(
    doc: &serde_json::Value,
    spec: &serde_json::Value,
    name: &str,
) -> Vec<String> {
    let mut problems = Vec::new();
    if let Some(required) = spec.get("required").and_then(|v| v.as_object()) {
        for (field, expected_type) in required {
            let allowed = allowed_type_names(expected_type);
            match doc.get(field) {
                None => problems.push(format!("{name}: missing required field `{field}`")),
                Some(value) => {
                    let actual = json_type_name(value);
                    if !allowed.contains(&actual) {
                        problems.push(format!(
                            "{name}.{field} is {actual}, want {}",
                            allowed.join("|")
                        ));
                    }
                }
            }
        }
    }
    if let Some(nested) = spec.get("nested").and_then(|v| v.as_object()) {
        for (field, inner_spec) in nested {
            let obj = doc.get(field).and_then(|v| v.as_object());
            let inner = inner_spec
                .as_object()
                .unwrap_or_else(|| panic!("{name}.nested.{field} must be an object"));
            for (inner_field, expected_type) in inner {
                let allowed = allowed_type_names(expected_type);
                match obj.and_then(|m| m.get(inner_field)) {
                    None => problems.push(format!(
                        "{name}.{field}.{inner_field}: missing nested field"
                    )),
                    Some(value) => {
                        let actual = json_type_name(value);
                        if !allowed.contains(&actual) {
                            problems.push(format!(
                                "{name}.{field}.{inner_field} is {actual}, want {}",
                                allowed.join("|")
                            ));
                        }
                    }
                }
            }
        }
    }
    if let Some(absent) = spec.get("absent").and_then(|v| v.as_array()) {
        for key in absent {
            let key = key.as_str().expect("absent entries must be strings");
            if doc.get(key).is_some() {
                problems.push(format!("{name}: must not carry `{key}`"));
            }
        }
    }
    problems
}

/// Pin `devmap --json` stdout against `protocols/devmap/stdio.v3.json` (legacy
/// replay) and `protocols/devmap/stdio.v4.json` (current host contract v4),
/// the shared wire contracts consumed by `backend/go_orchestrator/dc/devmap`.
#[test]
fn devmap_json_satisfies_stdio_v3_contract() {
    let contract_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/devmap/stdio.v3.json"
    );
    let raw = std::fs::read_to_string(contract_path)
        .unwrap_or_else(|e| panic!("read {contract_path}: {e}"));
    let contract: serde_json::Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {contract_path}: {e}"));
    assert_eq!(contract["contract"], "devmap-stdio/v3");
    assert_eq!(contract["host_contract_version"], 3);

    let assert_conforms = |name: &str, doc: &serde_json::Value| {
        let spec = &contract["documents"][name];
        assert!(
            spec.is_object(),
            "stdio.v3.json missing document spec `{name}`"
        );
        let problems = stdio_contract_problems(doc, spec, name);
        assert!(
            problems.is_empty(),
            "{name} departs from stdio.v3.json: {problems:?}\ndoc: {doc}"
        );
    };

    let root = fixture("stdio-contract-v3");
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_AUTHOR_NAME", "Contract Test")
            .env("GIT_AUTHOR_EMAIL", "contract@example.com")
            .env("GIT_COMMITTER_NAME", "Contract Test")
            .env("GIT_COMMITTER_EMAIL", "contract@example.com")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} failed to spawn: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    std::fs::write(
        root.join("app.py"),
        "COUNTER = 0\n\ndef run():\n    global COUNTER\n    COUNTER += 1\n    return COUNTER\n",
    )
    .unwrap();
    run_git(&["add", "app.py"]);
    run_git(&["commit", "-m", "initial"]);
    std::fs::write(root.join("helper.py"), "def helper():\n    return 42\n").unwrap();
    run_git(&["add", "helper.py"]);
    run_git(&["commit", "-m", "add helper"]);

    let build_out = run(&root, &["--json", "build", "."]);
    assert!(
        build_out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let build_doc = one_json_line(&build_out, "stdio contract build_result");
    assert_conforms("build_result", &build_doc);

    let status_out = run(&root, &["--json", "status"]);
    assert!(
        status_out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_doc = one_json_line(&status_out, "stdio contract status_result");
    assert_conforms("status_result", &status_doc);

    let access_out = run(
        &root,
        &[
            "--json", "access", "--depth", "2", "--budget", "2000", "--limit", "50", "COUNTER",
        ],
    );
    assert!(
        access_out.status.success(),
        "access failed: {}",
        String::from_utf8_lossy(&access_out.stderr)
    );
    let access_doc = one_json_line(&access_out, "stdio contract access_result");
    assert_conforms("access_result", &access_doc);

    let writers_out = run(
        &root,
        &[
            "--json", "writers", "--depth", "2", "--budget", "2000", "--limit", "50", "COUNTER",
        ],
    );
    assert!(
        writers_out.status.success(),
        "writers failed: {}",
        String::from_utf8_lossy(&writers_out.stderr)
    );
    let writers_doc = one_json_line(&writers_out, "stdio contract writers_result");
    assert_conforms("writers_result", &writers_doc);

    let mq_out = run(
        &root,
        &["--json", "merge-queue-plan", "--allow-degraded", "HEAD"],
    );
    assert!(
        matches!(mq_out.status.code(), Some(0) | Some(1)),
        "merge-queue-plan failed with {:?}: {}",
        mq_out.status.code(),
        String::from_utf8_lossy(&mq_out.stderr)
    );
    let mq_doc = one_json_line(&mq_out, "stdio contract merge_queue_plan_result");
    assert_conforms("merge_queue_plan_result", &mq_doc);

    let sc_out = run(
        &root,
        &[
            "--json",
            "semantic-conflicts",
            "--allow-degraded",
            "HEAD~1",
            "HEAD",
        ],
    );
    assert!(
        matches!(sc_out.status.code(), Some(0) | Some(1)),
        "semantic-conflicts failed with {:?}: {}",
        sc_out.status.code(),
        String::from_utf8_lossy(&sc_out.stderr)
    );
    let sc_doc = one_json_line(&sc_out, "stdio contract semantic_conflicts_result");
    assert_conforms("semantic_conflicts_result", &sc_doc);

    let err_out = run(&root, &["--json", "build", "does-not-exist"]);
    assert!(!err_out.status.success(), "missing root must fail");
    let err_doc = one_json_line(&err_out, "stdio contract error_envelope");
    assert_conforms("error_envelope", &err_doc);
}

/// Pin `devmap --json` stdout against `protocols/devmap/stdio.v4.json`,
/// including `repo_map_result`, `lean_tcb_result`, and unified nullable-string
/// `walk_incomplete` semantics across CLI reports and `DevMapCompletenessEnvelope` v2.
#[test]
fn devmap_json_satisfies_stdio_v4_contract() {
    let contract_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../protocols/devmap/stdio.v4.json"
    );
    let raw = std::fs::read_to_string(contract_path)
        .unwrap_or_else(|e| panic!("read {contract_path}: {e}"));
    let contract: serde_json::Value =
        serde_json::from_str(&raw).unwrap_or_else(|e| panic!("parse {contract_path}: {e}"));
    assert_eq!(contract["contract"], "devmap-stdio/v4");
    assert_eq!(
        contract["host_contract_version"],
        devmap_query::contract::HOST_CONTRACT_VERSION
    );

    let assert_conforms = |name: &str, doc: &serde_json::Value| {
        let spec = &contract["documents"][name];
        assert!(
            spec.is_object(),
            "stdio.v4.json missing document spec `{name}`"
        );
        let problems = stdio_contract_problems(doc, spec, name);
        assert!(
            problems.is_empty(),
            "{name} departs from stdio.v4.json: {problems:?}\ndoc: {doc}"
        );
    };

    let root = fixture("stdio-contract-v4");
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&root)
            .env("GIT_AUTHOR_NAME", "Contract Test")
            .env("GIT_AUTHOR_EMAIL", "contract@example.com")
            .env("GIT_COMMITTER_NAME", "Contract Test")
            .env("GIT_COMMITTER_EMAIL", "contract@example.com")
            .output()
            .unwrap_or_else(|e| panic!("git {args:?} failed to spawn: {e}"));
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init"]);
    std::fs::write(
        root.join("app.py"),
        "COUNTER = 0\n\ndef run():\n    global COUNTER\n    COUNTER += 1\n    return COUNTER\n",
    )
    .unwrap();
    run_git(&["add", "app.py"]);
    run_git(&["commit", "-m", "initial"]);
    std::fs::write(root.join("helper.py"), "def helper():\n    return 42\n").unwrap();
    run_git(&["add", "helper.py"]);
    run_git(&["commit", "-m", "add helper"]);

    let build_out = run(&root, &["--json", "build", "."]);
    assert!(
        build_out.status.success(),
        "build failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );
    let build_doc = one_json_line(&build_out, "stdio v4 build_result");
    assert_conforms("build_result", &build_doc);

    let status_out = run(&root, &["--json", "status"]);
    assert!(
        status_out.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status_out.stderr)
    );
    let status_doc = one_json_line(&status_out, "stdio v4 status_result");
    assert_conforms("status_result", &status_doc);
    assert_eq!(
        status_doc["host_contract_version"],
        devmap_query::contract::HOST_CONTRACT_VERSION,
        "status_result.host_contract_version must match HOST_CONTRACT_VERSION: {status_doc}"
    );

    let repo_map_out = run(&root, &["--json", "repo-map", "--budget", "500"]);
    assert!(
        repo_map_out.status.success(),
        "repo-map failed: {}",
        String::from_utf8_lossy(&repo_map_out.stderr)
    );
    let repo_map_doc = one_json_line(&repo_map_out, "stdio v4 repo_map_result");
    assert_conforms("repo_map_result", &repo_map_doc);
    assert!(
        repo_map_doc["walk_incomplete"].is_null() || repo_map_doc["walk_incomplete"].is_string(),
        "repo_map_result.walk_incomplete must be string or null: {repo_map_doc}"
    );

    let lean_tcb_out = run(&root, &["--json", "lean-tcb"]);
    assert!(
        lean_tcb_out.status.success(),
        "lean-tcb failed: {}",
        String::from_utf8_lossy(&lean_tcb_out.stderr)
    );
    let lean_tcb_doc = one_json_line(&lean_tcb_out, "stdio v4 lean_tcb_result");
    assert_conforms("lean_tcb_result", &lean_tcb_doc);
    assert!(
        lean_tcb_doc["walk_incomplete"].is_null() || lean_tcb_doc["walk_incomplete"].is_string(),
        "lean_tcb_result.walk_incomplete must be string or null: {lean_tcb_doc}"
    );

    let access_out = run(
        &root,
        &[
            "--json", "access", "--depth", "2", "--budget", "2000", "--limit", "50", "COUNTER",
        ],
    );
    assert!(
        access_out.status.success(),
        "access failed: {}",
        String::from_utf8_lossy(&access_out.stderr)
    );
    let access_doc = one_json_line(&access_out, "stdio v4 access_result");
    assert_conforms("access_result", &access_doc);

    let writers_out = run(
        &root,
        &[
            "--json", "writers", "--depth", "2", "--budget", "2000", "--limit", "50", "COUNTER",
        ],
    );
    assert!(
        writers_out.status.success(),
        "writers failed: {}",
        String::from_utf8_lossy(&writers_out.stderr)
    );
    let writers_doc = one_json_line(&writers_out, "stdio v4 writers_result");
    assert_conforms("writers_result", &writers_doc);

    let mq_out = run(
        &root,
        &["--json", "merge-queue-plan", "--allow-degraded", "HEAD"],
    );
    assert!(
        matches!(mq_out.status.code(), Some(0) | Some(1)),
        "merge-queue-plan failed with {:?}: {}",
        mq_out.status.code(),
        String::from_utf8_lossy(&mq_out.stderr)
    );
    let mq_doc = one_json_line(&mq_out, "stdio v4 merge_queue_plan_result");
    assert_conforms("merge_queue_plan_result", &mq_doc);

    let sc_out = run(
        &root,
        &[
            "--json",
            "semantic-conflicts",
            "--allow-degraded",
            "HEAD~1",
            "HEAD",
        ],
    );
    assert!(
        matches!(sc_out.status.code(), Some(0) | Some(1)),
        "semantic-conflicts failed with {:?}: {}",
        sc_out.status.code(),
        String::from_utf8_lossy(&sc_out.stderr)
    );
    let sc_doc = one_json_line(&sc_out, "stdio v4 semantic_conflicts_result");
    assert_conforms("semantic_conflicts_result", &sc_doc);

    // Verify union-type validation catches boolean or missing `walk_incomplete`
    // across access_result, writers_result, repo_map_result, and lean_tcb_result.
    for (name, sample) in [
        ("access_result", &access_doc),
        ("writers_result", &writers_doc),
        ("repo_map_result", &repo_map_doc),
        ("lean_tcb_result", &lean_tcb_doc),
    ] {
        let spec = &contract["documents"][name];
        let mut with_bool = sample.clone();
        with_bool["walk_incomplete"] = serde_json::Value::Bool(false);
        assert!(
            !stdio_contract_problems(&with_bool, spec, name).is_empty(),
            "{name} validator must reject boolean walk_incomplete"
        );
        let mut without_field = sample.clone();
        without_field
            .as_object_mut()
            .unwrap()
            .remove("walk_incomplete");
        assert!(
            !stdio_contract_problems(&without_field, spec, name).is_empty(),
            "{name} validator must reject missing walk_incomplete"
        );
        let mut with_reason = sample.clone();
        with_reason["walk_incomplete"] = serde_json::Value::String("stopped at depth 2".into());
        assert!(
            stdio_contract_problems(&with_reason, spec, name).is_empty(),
            "{name} validator must accept string walk_incomplete"
        );
    }

    // Verify FederatedStatusReport also serializes walk_incomplete as string | null.
    let ws_dir = root.join(".devmap");
    std::fs::create_dir_all(&ws_dir).unwrap();
    std::fs::write(
        ws_dir.join("workspace.json"),
        serde_json::json!({
            "schema_version": 1,
            "repositories": [{"name": "self", "root": "."}]
        })
        .to_string(),
    )
    .unwrap();
    let fed_out = run(
        &root,
        &[
            "--json",
            "federate",
            "status",
            "--workspace",
            ws_dir.join("workspace.json").to_str().unwrap(),
        ],
    );
    assert!(
        fed_out.status.success(),
        "federate status failed: {}",
        String::from_utf8_lossy(&fed_out.stderr)
    );
    let fed_doc = one_json_line(&fed_out, "stdio v4 federate status");
    assert!(
        fed_doc["walk_incomplete"].is_null() || fed_doc["walk_incomplete"].is_string(),
        "FederatedStatusReport.walk_incomplete must be string or null, got: {fed_doc}"
    );

    let err_out = run(&root, &["--json", "build", "does-not-exist"]);
    assert!(!err_out.status.success(), "missing root must fail");
    let err_doc = one_json_line(&err_out, "stdio v4 error_envelope");
    assert_conforms("error_envelope", &err_doc);
}
