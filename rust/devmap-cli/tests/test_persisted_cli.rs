use std::fs;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Unique per call, not merely per instant: `SystemTime` ticks every 1 us here,
/// so same-microsecond callers would otherwise share one fixture directory.
fn temp_root() -> std::path::PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock must be after epoch")
        .as_nanos();
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "devmap-persisted-cli-{}-{stamp}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(root.join("src")).expect("create fixture tree");
    root
}

fn staleness_query(root: &std::path::Path, args: &[&str]) -> serde_json::Value {
    // Debug binary walks can exceed the 30ms default under concurrent load;
    // `cli_lazy_freshness_walk` covers the default 30ms budget and overrun.
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("DEVMAP_CLI_FRESHNESS_BUDGET_MS", "120000")
        .args(["--json", "--progress", "never", "--db"])
        .arg(root.join("index.sqlite"))
        .args(args)
        .output()
        .expect("run navigation probe");
    assert!(
        output.status.success(),
        "{args:?}: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("navigation returns JSON")
}

#[test]
fn staleness_audit_navigation_survives_repeated_edits_and_rebuilds() {
    let root = temp_root();
    let target = root.join("src/target.py");
    let original = "def durable_symbol():\n    return 1\n";
    let changed = "def renamed_symbol():\n    return 2\n";
    assert_eq!(
        original.len(),
        changed.len(),
        "same-sized edit defeats size-only checks"
    );
    fs::write(&target, original).unwrap();
    fs::write(
        root.join("src/caller.py"),
        "from target import durable_symbol\n\ndef caller():\n    return durable_symbol()\n",
    )
    .unwrap();
    staleness_query(&root, &["build", "."]);
    // 20 cycles by default; `DEVMAP_FRESHNESS_SOAK_CYCLES` lengthens the same
    // loop into the freshness soak. The test is not ignored; the default run
    // stays short.
    let cycles: usize = std::env::var("DEVMAP_FRESHNESS_SOAK_CYCLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20);
    for cycle in 0..cycles {
        let fresh = staleness_query(&root, &["status"]);
        assert_eq!(fresh["is_fresh"], true, "cycle {cycle}: {fresh}");
        fs::write(&target, changed).unwrap();
        let stale = staleness_query(&root, &["status"]);
        assert_eq!(
            stale["is_fresh"], false,
            "quiet queue cannot imply freshness"
        );
        assert_eq!(stale["pending_count"], 0);
        assert_eq!(stale["query_ready"], true);
        let hits = staleness_query(&root, &["search", "durable_symbol"]);
        assert_eq!(hits["items"][0]["symbol_name"], "durable_symbol");
        assert_eq!(hits["items"][0]["source_span"], "");
        assert!(hits["items"][0]["source_unavailable_reason"]
            .as_str()
            .unwrap()
            .contains("changed"));
        assert_eq!(
            staleness_query(&root, &["search", "renamed_symbol"])["total"],
            0
        );
        let unaffected = staleness_query(&root, &["search", "caller"]);
        assert!(unaffected["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["source_span"]
                .as_str()
                .is_some_and(|s| s.contains("def caller"))));
        for args in [
            vec!["deps", "src/caller.py"],
            vec!["impact", "durable_symbol"],
            vec!["trace", "caller", "durable_symbol"],
            vec!["dead"],
        ] {
            let response = staleness_query(&root, &args);
            assert_eq!(response["resolution"], "Available", "{args:?}: {response}");
            let freshness = response
                .get("source_freshness")
                .expect("query envelopes must carry source_freshness");
            assert_eq!(
                freshness.get("fresh").and_then(|v| v.as_bool()),
                Some(false),
                "{args:?}: bounded CLI lazy walk must report stale source tree: {freshness}"
            );
            assert!(
                freshness
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .is_some_and(|reason| !reason.is_empty()),
                "{args:?}: stale freshness must name why: {freshness}"
            );
        }
        // Opting out skips the CLI lazy walk and leaves freshness unverified.
        let opt_out = staleness_query(&root, &["--no-freshness-walk", "impact", "durable_symbol"]);
        let opt_out_freshness = opt_out
            .get("source_freshness")
            .expect("opt-out query must carry source_freshness");
        assert!(
            opt_out_freshness.get("fresh").is_some_and(|v| v.is_null()),
            "--no-freshness-walk must report fresh=null: {opt_out_freshness}"
        );
        assert!(
            opt_out_freshness
                .get("reason")
                .and_then(|v| v.as_str())
                .is_some_and(|reason| !reason.is_empty()),
            "--no-freshness-walk must name why: {opt_out_freshness}"
        );
        let explore = staleness_query(&root, &["explore", "durable_symbol"]);
        assert_eq!(explore["definitions"]["shown"], 1);
        staleness_query(&root, &["build", "."]);
        assert_eq!(staleness_query(&root, &["status"])["is_fresh"], true);
        let rebuilt = staleness_query(&root, &["search", "renamed_symbol"]);
        assert_ne!(
            rebuilt["source_freshness"]["fresh"], false,
            "cycle {cycle}: a just-rebuilt store must never report fresh=false: {rebuilt}"
        );
        assert_eq!(
            staleness_query(&root, &["search", "renamed_symbol"])["total"],
            1
        );
        assert_eq!(
            staleness_query(&root, &["search", "durable_symbol"])["total"],
            0
        );
        fs::write(&target, original).unwrap();
        staleness_query(&root, &["build", "."]);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn staleness_audit_add_rename_delete_and_restore_are_not_silent() {
    let root = temp_root();
    let source = "def durable_symbol():\n    return 1\n";
    let target = root.join("src/target.py");
    fs::write(&target, source).unwrap();
    staleness_query(&root, &["build", "."]);
    let added = root.join("src/added.py");
    fs::write(&added, "def newly_added(): return 3\n").unwrap();
    assert_eq!(staleness_query(&root, &["status"])["is_fresh"], false);
    assert_eq!(
        staleness_query(&root, &["search", "newly_added"])["total"],
        0
    );
    staleness_query(&root, &["build", "."]);
    assert_eq!(
        staleness_query(&root, &["search", "newly_added"])["total"],
        1
    );
    fs::rename(&target, root.join("src/renamed.py")).unwrap();
    assert_eq!(staleness_query(&root, &["status"])["is_fresh"], false);
    let stale = staleness_query(&root, &["search", "durable_symbol"]);
    assert_eq!(stale["items"][0]["file_path"], "src/target.py");
    assert_eq!(stale["items"][0]["source_span"], "");
    assert!(stale["items"][0]["source_unavailable_reason"].is_string());
    staleness_query(&root, &["build", "."]);
    assert_eq!(
        staleness_query(&root, &["search", "durable_symbol"])["items"][0]["file_path"],
        "src/renamed.py"
    );
    fs::remove_file(root.join("src/renamed.py")).unwrap();
    assert_eq!(staleness_query(&root, &["status"])["is_fresh"], false);
    staleness_query(&root, &["build", "."]);
    assert_eq!(
        staleness_query(&root, &["search", "durable_symbol"])["total"],
        0
    );
    fs::write(&target, source).unwrap();
    staleness_query(&root, &["build", "."]);
    assert_eq!(staleness_query(&root, &["status"])["is_fresh"], true);
    assert_eq!(
        staleness_query(&root, &["search", "durable_symbol"])["items"][0]["source_span"],
        source.trim_end()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn query_commands_do_not_rebuild_or_require_sources() {
    let root = temp_root();
    let db = root.join("index.sqlite");
    fs::write(
        root.join("src/target.py"),
        "def durable_symbol():\n    return 1\n",
    )
    .expect("write fixture");
    fs::write(
        root.join("src/caller.py"),
        "from target import durable_symbol\n\ndef caller():\n    return durable_symbol()\n",
    )
    .expect("write caller fixture");

    let binary = env!("CARGO_BIN_EXE_devmap");
    let build = Command::new(binary)
        .args(["--json", "--db"])
        .arg(&db)
        .arg("build")
        .arg(&root)
        .output()
        .expect("run build");
    assert!(
        build.status.success(),
        "build failed: stdout={} stderr={}",
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );

    fs::remove_dir_all(root.join("src")).expect("remove source tree after persistence");
    let query = Command::new(binary)
        .current_dir(&root)
        .args(["--json", "--db"])
        .arg(&db)
        .args(["search", "durable_symbol"])
        .output()
        .expect("run persisted query");
    assert!(
        query.status.success(),
        "query failed: stdout={} stderr={}",
        String::from_utf8_lossy(&query.stdout),
        String::from_utf8_lossy(&query.stderr)
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&query.stdout).expect("query returns JSON");
    assert_eq!(payload["total"], 1);
    assert_eq!(payload["items"][0]["symbol_name"], "durable_symbol");

    for (command, expected_available) in [
        (vec!["deps", "src/caller.py"], true),
        (vec!["impact", "src/target.py"], true),
        (vec!["trace", "src/caller.py"], true),
        (vec!["dead"], true),
        (vec!["snapshots", "src/target.py"], true),
    ] {
        let output = Command::new(binary)
            .current_dir(&root)
            .args(["--json", "--db"])
            .arg(&db)
            .args(&command)
            .output()
            .expect("run persisted command");
        assert!(
            output.status.success(),
            "persisted {:?} failed: stdout={} stderr={}",
            command,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let value: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("command returns JSON");
        if expected_available {
            assert_eq!(value["resolution"], "Available", "command={command:?}");
        }
    }

    let manifest_path = root.join("manifest.json");
    let manifest = Command::new(binary)
        .current_dir(&root)
        .args(["--json", "--db"])
        .arg(&db)
        .arg("manifest")
        .arg(&root)
        .arg("--output")
        .arg(&manifest_path)
        .output()
        .expect("run persisted manifest");
    assert!(
        manifest.status.success(),
        "manifest failed: {}",
        String::from_utf8_lossy(&manifest.stderr)
    );
    assert!(manifest_path.is_file());

    let scoped_trace = Command::new(binary)
        .current_dir(&root)
        .args(["--json", "--db"])
        .arg(&db)
        .args(["trace", "src/caller.py", "durable_symbol"])
        .output()
        .expect("run scoped trace");
    assert!(
        scoped_trace.status.success(),
        "scoped trace failed: stdout={} stderr={}",
        String::from_utf8_lossy(&scoped_trace.stdout),
        String::from_utf8_lossy(&scoped_trace.stderr)
    );
    let scoped: serde_json::Value =
        serde_json::from_slice(&scoped_trace.stdout).expect("scoped trace returns JSON");
    assert_eq!(scoped["resolution"], "Available");
    assert_eq!(scoped["items"].as_array().map(Vec::len), Some(1));
    assert_eq!(scoped["items"][0]["source_file"], "src/caller.py");
    // Edge endpoints are graph identities, not bare words, so a trace item can
    // be joined back to the node it names.
    assert_eq!(
        scoped["items"][0]["target_symbol"],
        "src/target.py::durable_symbol"
    );

    fs::remove_dir_all(&root).expect("remove fixture tree");
}

#[test]
fn navigation_never_migrates_a_live_older_store() {
    let root = temp_root();
    fs::write(
        root.join("src/target.py"),
        "def upgrade_probe():\n    return 1\n",
    )
    .unwrap();
    staleness_query(&root, &["build", "."]);
    let db = root.join("index.sqlite");
    let before = staleness_query(&root, &["status"])["generation_id"].clone();
    {
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection.execute_batch("ALTER TABLE pending_paths DROP COLUMN revision; DROP TABLE pending_state; PRAGMA user_version=19;").unwrap();
    }
    for args in [
        vec!["search", "upgrade_probe"],
        vec!["impact", "upgrade_probe"],
        vec!["repair"],
        vec!["repair", "--schema", "--pending"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .args(["--db"])
            .arg(&db)
            .args(&args)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "{args:?} implicitly accepted an older schema"
        );
        let connection = rusqlite::Connection::open(&db).unwrap();
        assert_eq!(
            connection
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i32>(0))
                .unwrap(),
            19,
            "{args:?} must not upgrade a live store as a side effect"
        );
    }
    staleness_query(&root, &["repair", "--schema"]);
    assert_eq!(staleness_query(&root, &["status"])["generation_id"], before);
    assert_eq!(
        staleness_query(&root, &["search", "upgrade_probe"])["total"],
        1
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn generation_build_does_not_write_a_disposable_copy_of_every_extraction() {
    let root = temp_root();
    fs::write(root.join("src/one.py"), "def first(): return 1\n").unwrap();
    let db = root.join("index.sqlite");
    drop(devmap_store::Store::open(&db).unwrap());
    // Observed by row count. A trigger that aborts the insert would say the
    // same thing, but a store carrying a trigger is refused at open, since a
    // shipped store's triggers are somebody else's SQL.
    let persisted_copies = || -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("SELECT count(*) FROM extraction_cache", [], |row| {
                row.get(0)
            })
            .unwrap()
    };
    staleness_query(&root, &["build", "."]);
    fs::write(root.join("src/two.py"), "def second(): return 2\n").unwrap();
    let next = staleness_query(&root, &["build", "."]);
    assert_eq!(next["files_indexed"], 2);
    assert_eq!(
        next["file_progress"]["extraction"]["cache_hits"], 1,
        "the committed generation still serves unchanged extraction payloads"
    );
    assert_eq!(staleness_query(&root, &["search", "first"])["total"], 1);
    assert_eq!(staleness_query(&root, &["search", "second"])["total"], 1);
    assert_eq!(
        persisted_copies(),
        0,
        "generation builds must persist extraction payloads once"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn cli_affected_since_until_plan_evaluates_unindexed_merge_and_preserves_legacy_schema() {
    let root = temp_root();
    let git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(&root)
            .args(args)
            .output()
            .expect("git must be available");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    git(&["init"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);

    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/app\"]\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("crates/app/src")).unwrap();
    fs::write(
        root.join("crates/app/Cargo.toml"),
        "[package]\nname = \"cli-demo-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    fs::write(
        root.join("crates/app/src/lib.rs"),
        "pub fn greet() -> &'static str { \"hi\" }\n",
    )
    .unwrap();

    git(&["add", "."]);
    git(&["commit", "-m", "base"]);
    let base_sha = git(&["rev-parse", "HEAD"]);

    // Build index ONLY at base_sha.
    staleness_query(&root, &["build", "."]);

    // Legacy caller without --plan or --since keeps exact existing schema.
    let legacy = staleness_query(&root, &["affected", "crates/app/src/lib.rs"]);
    assert!(legacy.get("tests").is_some());
    assert!(legacy.get("blast_radius").is_some());
    assert!(
        legacy.get("full_suite_required").is_none(),
        "legacy affected must omit full_suite_required: {legacy}"
    );
    assert!(
        legacy.get("commands").is_none(),
        "legacy affected must omit commands: {legacy}"
    );

    // Create an unindexed speculative commit (do NOT run `devmap build` again).
    fs::write(
        root.join("crates/app/src/lib.rs"),
        "pub fn greet() -> &'static str { \"hello\" }\n",
    )
    .unwrap();
    git(&["add", "crates/app/src/lib.rs"]);
    git(&["commit", "-m", "unindexed speculative merge"]);
    let merge_sha = git(&["rev-parse", "HEAD"]);

    let planned = staleness_query(
        &root,
        &[
            "affected", "--since", &base_sha, "--until", &merge_sha, "--plan",
        ],
    );
    assert_eq!(planned["full_suite_required"], serde_json::json!(false));
    let cmds = planned["commands"]
        .as_array()
        .expect("commands must be an array");
    assert!(
        cmds.iter()
            .any(|c| c["argv"] == serde_json::json!(["cargo", "test", "-p", "cli-demo-app"])),
        "expected cargo test -p cli-demo-app in {cmds:?}"
    );

    fs::remove_dir_all(root).unwrap();
}
