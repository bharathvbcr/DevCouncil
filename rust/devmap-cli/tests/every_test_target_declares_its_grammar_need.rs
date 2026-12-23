//! Every integration test is classified against the `parse` feature.
//!
//! `devmap-extract`'s `parse` feature is off in the shape an embedder links —
//! GitPulse links `devmap-query` to answer impact queries and indexes nothing —
//! and `.github/workflows/rust.yml` builds and tests that shape per crate.
//!
//! It has now silently broken three times. The mechanism is always the same: a
//! test file lands that uses a `#[cfg(feature = "parse")]` item, nobody adds a
//! `[[test]] required-features` entry for it, and **one unresolved import fails
//! the whole target**. A build error reads as "this target is not meant to be
//! tested" rather than as a failure, so it survives review — and the CI job
//! that would catch it is on a branch that has never been pushed, so it has
//! never actually run.
//!
//! This test closes that loop locally, in the default configuration, where it
//! runs on every `cargo test`. It does not decide whether a target needs a
//! grammar — a compiler does that, and this cannot — it asserts that **somebody
//! decided**: every file under `tests/` is either declared `required-features =
//! ["parse"]` or named below as feature-off-safe. A new test file is a failure
//! until it is classified, which is the only version of this check that cannot
//! rot.
//!
//! Both directions fail closed. A stale name in either list — a target renamed
//! or deleted — is a failure too, because a list that no longer describes the
//! tree is how the previous two regressions became invisible.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Targets that build and run with `parse` off.
///
/// Each touches only the model types, the walker, the store or the artifacts —
/// never a grammar. Adding a name here is a claim that
/// `cargo test -p <crate> --no-default-features` compiles and runs it, and the
/// CI job in `.github/workflows/rust.yml` is what proves it.
const FEATURE_OFF_SAFE: &[(&str, &[&str])] = &[
    (
        "devmap-extract",
        &[
            "a_cache_verdict_answers_for_the_root_it_was_asked",
            "a_deadline_reaches_the_children_the_child_started",
            "a_subprocess_is_bounded_in_time_and_bytes",
            "an_unreadable_subtree_is_a_hole_not_a_dead_build",
            "cache_tag_security",
            // Manifest parsing only (`gomod.rs`'s Cargo reader). Verified with
            // `cargo check -p devmap-extract --no-default-features --all-targets`
            // and run feature-off (4 passed).
            "cargo_manifests_collect",
            "discovery_stays_inside_the_root",
            // Reads `docs/devmap/DIVERGENCES.md` and nothing else.
            "divergences_x42_names_swift",
            "global_excludes_are_one_rule",
            // The build script's lockfile lookup, compiled into the test by
            // `#[path]`; its one stamped-version check is gated on `parse`
            // inside the module. Verified with `cargo check -p devmap-extract
            // --no-default-features --all-targets`.
            "grammar_lockfile",
            "ignore_rule_tolerance",
            "one_ignore_owner",
            "path_policy_and_excludes",
            "python_source_roots_collect",
            "reliability_source_reads",
            "safe_fs_controls",
            // Walker only; the bounded scan reads source text, never a grammar.
            // Verified with `cargo check -p devmap-extract --no-default-features
            // --all-targets`.
            "scan_tree_bounded",
            "swift_targets_collect",
            "the_bounded_runner_under_hostile_children",
            "workspaces_collect",
        ],
    ),
    (
        "devmap-resolve",
        &[
            "resolution_kind_is_one_owner",
            // Runs `testdata/rust-compile-fail/check.sh` with `rustc`; uses only
            // `std`. Verified with `cargo check -p devmap-resolve
            // --no-default-features --all-targets`.
            "rust_compile_fail_record",
        ],
    ),
    (
        // `dc-regress` has no `parse` feature to gate on: it answers from a
        // graph it is handed and from git, and never builds one. Listing it
        // here is what brings it under this check at all — the crate list is
        // this constant, so a crate absent from it is a crate whose targets
        // nobody has classified and nobody would notice.
        //
        // Verified with `cargo check -p dc-regress --no-default-features
        // --all-targets`, which is this test's own instruction.
        "dc-regress",
        &[
            "against_a_real_repository",
            "blob_reads_and_budget",
            // Budgeted scans and merge summaries over a fake graph and real
            // git; no grammar. Verified with `cargo check -p dc-regress
            // --no-default-features --all-targets`.
            "budgeted_partial_coverage",
            // Diff-prefix and odd-path parsing against real git; no grammar.
            // Verified with `cargo check -p dc-regress --no-default-features
            // --all-targets`.
            "change_paths",
            "change_to_impact",
            "hostile_change",
            "hostile_input",
            // Compiles feature-off: `dc-regress` has no `parse` feature and
            // answers from a handed graph. Verified with
            // `cargo check -p dc-regress --no-default-features --all-targets`.
            "owners_and_test_signal",
            "owners_inherited_pathspec_env",
            "owners_literal_pathspecs",
            "repository_git_config",
        ],
    ),
    (
        "devmap-analyze",
        &[
            "adversarial_analyze",
            // Synthetic Extraction/ResolvedEdge/CloneCandidate fixtures only;
            // no tree-sitter grammar. Verified with `cargo check -p devmap-analyze
            // --no-default-features --all-targets` and `cargo test -p devmap-analyze
            // --no-default-features --test partitioned_scc_and_streaming_clones`.
            "partitioned_scc_and_streaming_clones",
            "pdg_bounds",
            "transitive_oracle",
            "traversal_allocation",
        ],
    ),
    (
        "devmap-query",
        &[
            // Its generations are written by SQL, and its parity module is
            // behind `parse` inside the file.
            "a_donor_is_checked_without_grammars",
            "a_nan_floor_is_refused",
            // Exists to run without grammars: GitPulse's shape.
            "a_query_only_build_can_call_a_store_current",
            "artifact_writer_security",
            "artifacts_sidecar_adversarial",
            "documentation_visibility",
            "git_is_bounded_on_the_artifact_path",
            "guide_write_security",
            "host_artifact_provider",
            "repository_git_config",
            // `stat_key` and `read_bounded` are std plus one `O_NONBLOCK`
            // flag; nothing in this target reaches a grammar. Verified with
            // `cargo check -p devmap-query --no-default-features
            // --all-targets`, which is this test's own instruction.
            "stat_memo_spawns_are_test_only",
            "subsystem_handoff_paths_are_computed",
            "subsystem_roles_and_file_kinds_are_computed",
            "the_repository_inventory_bounds_are_honest",
            "the_freshness_inventory_counts_only_what_discovery_can_index",
            "tooltip_security",
            "viz_projection",
            "workspace_registry_concurrency",
        ],
    ),
    (
        // These targets read persisted model/storage data. Every target that
        // builds a generation from extracted source is gated in the manifest.
        //
        // Until `devmap-serve` stopped being a dev-dependency of the store,
        // this list named eleven targets that could not compile without
        // grammars: unification turned `parse` back on for the store's whole
        // test build, so `cargo test -p devmap-store --no-default-features`
        // compiled them with it and the list looked true.
        // `no_feature_off_crate_turns_parse_back_on_through_its_test_build`
        // is what keeps it true.
        "devmap-store",
        &[
            "a_corrupt_analysis_is_not_an_absent_one",
            // Both compile feature-off, checked with
            // `cargo check -p devmap-store --no-default-features --all-targets`.
            "a_donor_csr_is_kept_only_for_the_generation_it_was_checked_against",
            // Store opens and the WAL lock protocol; no extraction anywhere.
            "a_second_open_keeps_the_first_connections_locks",
            "a_refusal_names_its_reason_not_a_parameter",
            "a_store_created_beside_foreign_sidecars_removes_them",
            "adversarial_store_without_grammars",
            // Store opens, the writer lock and sidecar placement; no extraction.
            // Verified with `cargo check -p devmap-store --no-default-features
            // --all-targets`.
            "creation_sweep_holds_the_writer_lock",
            // The mapped-CSR reader and writer tests and the reader memory
            // bound: store files and sidecars only. Verified with
            // `cargo check -p devmap-store --no-default-features --all-targets`
            // and run feature-off.
            "csr_mapped_file_changes",
            "csr_reader_refuses_hostile_files",
            "csr_rewrite_keeps_mapped_readers",
            "csr_write_keeps_mode",
            "reader_memory",
            "embedded_reader",
            "git_head_validates",
            // Its generation row is written by SQL: a build without grammars
            // writes none.
            "head_stamp_without_grammars",
            "kernel_defects",
            "managed_write_security",
            "migration_ladder",
            "one_schema_no_shadow_tables",
            "one_symlink_rule",
            "page_size_and_index_contracts",
            // Reads this crate's own source files; no store, no extraction.
            "raw_open_contract",
            // Store opens and hand-stamped schema rows; no extraction anywhere.
            "reader_floor",
            // Compares two crate constants with protocols/schema-versions/v1.json;
            // no store, no extraction. Verified with
            // `cargo check -p devmap-store --no-default-features --all-targets`.
            "schema_versions_manifest",
            "store_hardening_without_grammars",
            "write_breakdown_without_grammars",
        ],
    ),
];

fn workspace_root() -> PathBuf {
    // `CARGO_MANIFEST_DIR` is `<workspace>/devmap-cli`.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("the crate lives one level below the workspace root")
        .to_path_buf()
}

/// Names declared `required-features = ["parse"]` in one crate's manifest.
///
/// Parsed from the text rather than through a TOML crate, so it carries its own
/// proof: a parser that matched nothing would make this whole test vacuous,
/// which is the failure mode it exists to prevent, so the caller asserts the
/// count it found against the tree.
fn gated_targets(manifest: &str) -> BTreeSet<String> {
    let mut gated = BTreeSet::new();
    let mut lines = manifest.lines().peekable();
    while let Some(line) = lines.next() {
        if line.trim() != "[[test]]" {
            continue;
        }
        let mut name = None;
        let mut required = false;
        // A `[[test]]` block runs to the next table header or a blank line.
        for entry in lines.by_ref() {
            let entry = entry.trim();
            if entry.is_empty() || entry.starts_with('[') {
                break;
            }
            if let Some(rest) = entry.strip_prefix("name = ") {
                name = Some(rest.trim_matches(['"', ' ']).to_string());
            }
            if entry.starts_with("required-features") && entry.contains("\"parse\"") {
                required = true;
            }
        }
        if let (Some(name), true) = (name, required) {
            gated.insert(name);
        }
    }
    gated
}

/// Modules of a crate's one consolidated target (`tests/it.rs`) declared
/// `#[cfg(feature = "parse")]`, and every module it declares.
///
/// The consolidation moved the classification from `[[test]]` entries into
/// `cfg` lines, so this reads them: a `mod x;` directly under that attribute is
/// gated, any other `mod x;` is not.
fn consolidated_modules(it_rs: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut gated = BTreeSet::new();
    let mut all = BTreeSet::new();
    let mut previous_is_parse_gate = false;
    for line in it_rs.lines() {
        let line = line.trim();
        if let Some(name) = line
            .strip_prefix("mod ")
            .and_then(|rest| rest.strip_suffix(';'))
        {
            all.insert(name.to_string());
            if previous_is_parse_gate {
                gated.insert(name.to_string());
            }
        }
        previous_is_parse_gate = line == "#[cfg(feature = \"parse\")]";
    }
    (gated, all)
}

#[test]
fn every_integration_test_is_classified_against_the_parse_feature() {
    let root = workspace_root();
    let mut problems = Vec::new();
    let mut total_files = 0usize;

    for (crate_name, safe) in FEATURE_OFF_SAFE {
        let crate_dir = root.join(crate_name);
        let manifest = std::fs::read_to_string(crate_dir.join("Cargo.toml"))
            .unwrap_or_else(|error| panic!("{crate_name}/Cargo.toml unreadable: {error}"));
        let mut gated = gated_targets(&manifest);
        let safe: BTreeSet<String> = safe.iter().map(|name| name.to_string()).collect();
        // A crate with a consolidated target keeps its classification in the
        // `mod` lines of tests/it.rs. `it` itself is the harness, not a file to
        // classify, and a file that appears there is a module, not a target.
        let consolidated = std::fs::read_to_string(crate_dir.join("tests/it.rs")).ok();
        if let Some(it_rs) = &consolidated {
            let (gated_modules, all_modules) = consolidated_modules(it_rs);
            // A parse that found no module would make this vacuous.
            assert!(
                all_modules.len() > 10,
                "{crate_name}: tests/it.rs declares only {} modules; the parse is broken",
                all_modules.len()
            );
            gated.extend(gated_modules);
            gated.remove("it");
        }

        let mut files = BTreeSet::new();
        for entry in std::fs::read_dir(crate_dir.join("tests"))
            .unwrap_or_else(|error| panic!("{crate_name}/tests unreadable: {error}"))
        {
            let path = entry.expect("a readable directory entry").path();
            if path.extension().is_some_and(|ext| ext == "rs")
                && path.file_stem().is_some_and(|stem| stem != "it")
            {
                files.insert(
                    path.file_stem()
                        .expect("a .rs file has a stem")
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
        total_files += files.len();

        for unclassified in files.difference(&gated.union(&safe).cloned().collect()) {
            problems.push(format!(
                "{crate_name}: tests/{unclassified}.rs is neither declared \
                 `required-features = [\"parse\"]` in Cargo.toml nor listed in \
                 FEATURE_OFF_SAFE. Build it with \
                 `cargo check -p {crate_name} --no-default-features --all-targets`: \
                 if it compiles, add it to FEATURE_OFF_SAFE; if it does not, add a \
                 `[[test]]` entry with `required-features = [\"parse\"]`."
            ));
        }
        // A name in either list that no longer names a file is stale, and a
        // stale list is how the last two regressions stayed invisible.
        for stale in gated.difference(&files) {
            problems.push(format!(
                "{crate_name}: Cargo.toml declares a `[[test]]` named {stale:?} \
                 but tests/{stale}.rs does not exist"
            ));
        }
        for stale in safe.difference(&files) {
            problems.push(format!(
                "{crate_name}: FEATURE_OFF_SAFE names {stale:?} but \
                 tests/{stale}.rs does not exist"
            ));
        }
        // Both at once is a contradiction, not a belt-and-braces. A target
        // declared `required-features = ["parse"]` is skipped with the feature
        // off, so calling it feature-off-safe claims coverage that is not
        // there — and the union above would have hidden it.
        for both in gated.intersection(&safe) {
            problems.push(format!(
                "{crate_name}: {both:?} is declared `required-features = \
                 [\"parse\"]` *and* listed in FEATURE_OFF_SAFE. A gated target \
                 does not run with the feature off, so it is not feature-off-safe \
                 — drop it from one of the two."
            ));
        }
    }

    assert!(
        total_files > 90,
        "only {total_files} test files were found across the {} crates named in \
         FEATURE_OFF_SAFE — the walk or the manifest parse is broken, and a \
         check that could not run must not report the same green as one that ran",
        FEATURE_OFF_SAFE.len()
    );
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

/// A crate named in FEATURE_OFF_SAFE must really build its tests without
/// `parse`, which a manifest that classifies every target does not prove.
///
/// `devmap-store` took `devmap-serve` as a dev-dependency with default
/// features. Feature unification then switched `parse` back on for the store,
/// for `devmap-extract` and for every crate between them, but only in the test
/// build, where `cargo check` without `--tests` never looks. So
/// `cargo test -p devmap-store --no-default-features` compiled every listed
/// target with grammars, and eleven of them could not have compiled without.
/// The list above was right about the file names and wrong about the build.
///
/// `cargo tree` is asked rather than the manifests read, because unification
/// is the resolver's decision and only the resolver can state it. The tree is
/// inverted on `devmap-extract`, so it names every feature of it that the
/// test build enables and the edge that enabled it.
#[test]
fn no_feature_off_crate_turns_parse_back_on_through_its_test_build() {
    use devmap_extract::subprocess::{run_bounded, Bounds};

    let root = workspace_root();
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut problems = Vec::new();
    for (crate_name, _) in FEATURE_OFF_SAFE {
        let mut command = std::process::Command::new(&cargo);
        command
            .arg("tree")
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .args(["--offline", "-p", crate_name, "--no-default-features"])
            .args(["-e", "features,normal,dev", "-i", "devmap-extract"]);
        let output = run_bounded(
            &mut command,
            Bounds {
                deadline: std::time::Duration::from_secs(120),
                stdout_cap: 1024 * 1024,
                stderr_cap: 16 * 1024,
            },
        )
        .unwrap_or_else(|failure| panic!("{crate_name}: cargo tree did not run: {failure}"));
        assert!(
            output.status.success() && !output.stdout_truncated,
            "{crate_name}: cargo tree did not answer in full (status {}, truncated {}): {}",
            output.status,
            output.stdout_truncated,
            output.stderr_trimmed()
        );
        let tree = output.stdout_lossy();
        // An empty or unrelated answer is a check that did not run, and must
        // not read as a tree with no `parse` in it.
        assert!(
            tree.starts_with("devmap-extract v"),
            "{crate_name}: cargo tree did not root its answer at devmap-extract:\n{tree}"
        );
        if tree.contains("devmap-extract feature \"parse\"") {
            problems.push(format!(
                "{crate_name}: `cargo test -p {crate_name} --no-default-features` \
                 builds devmap-extract with `parse`, so no target listed for it in \
                 FEATURE_OFF_SAFE runs without grammars. Look for a dependency or \
                 dev-dependency that takes a parsing crate with its default \
                 features:\n{tree}"
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}
