//! The one integration-test target of `devmap-cli`.
//!
//! Each file under `tests/` used to be its own target, and every target linked
//! the whole dependency graph, including all the tree-sitter grammars, into a
//! binary of its own (about 70 MiB each). They are modules of this one target
//! instead, so the link is paid once. Test names are now prefixed with their
//! file's name (`cargo test -p devmap-cli --test it -- <file>::`).
//!
//! * A file that needs `parse` is declared `#[cfg(feature = "parse")]` here;
//!   `every_test_target_declares_its_grammar_need` reads these lines.
//! * A file that must own its process (it changes the process environment, or
//!   counts the process's threads) stays a target of its own: it is listed in
//!   `ISOLATED` and has a `[[test]]` entry in Cargo.toml.
//! * `autotests = false`, so a new file under `tests/` is not silently built
//!   as a separate target or silently skipped: `every_test_file_is_a_module`
//!   fails until it is declared here or isolated.

include!("../../testsupport/scratch.rs");

mod a_background_mode_writes_a_durable_log;
mod a_budget_refused_file_is_re_extracted_by_the_next_build;
mod a_build_names_its_parse_budget_outcome;
mod a_call_blind_file_names_its_hole;
mod a_damaged_store_is_reported_and_refused;
mod a_dead_verdict_lands_on_an_unchanged_file_under_a_narrowed_write;
mod a_disabled_rung_marks_the_store_partial;
mod a_document_v49_could_not_read_is_named;
mod a_held_delta_writer_lock_holds_off_sync_delta;
#[cfg(unix)]
mod a_host_command_never_resolves_from_the_working_directory;
mod a_legacy_base_store_pointer_is_refused_by_name;
mod a_manifest_rewrite_keeps_unchanged_blocks;
mod a_message_literal_has_no_run_of_spaces;
mod a_named_root_must_be_a_directory;
mod a_nested_class_never_answers_an_unrelated_import;
mod a_one_file_edit_writes_one_file_of_rows;
mod a_python_index_is_named_not_migrated;
mod a_read_arm_does_not_run_git_log;
mod a_refusal_is_printed_once;
mod a_relative_root_is_resolved_once;
mod a_resolution_budget_degrades_and_is_named;
mod a_resolver_verdict_lands_on_an_unchanged_file_under_a_narrowed_write;
mod a_root_anchor_replaces_a_baked_store_path;
mod a_seeded_worktree_store_is_a_cold_builds_graph;
mod a_serve_waiting_on_a_seed_names_the_state;
mod a_store_says_where_its_index_was_made;
mod a_v94_python_extraction_is_not_served_after_the_bump;
mod a_v96_swift_extraction_is_not_served_after_the_bump;
mod a_v97_extraction_is_not_served_after_the_bump;
mod a_v98_extraction_is_not_served_after_the_bump;
#[cfg(unix)]
mod a_workspace_registry_is_trusted_only_when_untracked;
mod agents_install;
mod api_views_are_honest;
mod arch_check_and_history;
mod artifacts_say_when_they_lag_the_store;
mod ast_reports_its_own_totals;
mod attack_ah_damaged_store;
mod attack_build_cancel;
mod attack_dsr_quarantine_ownership;
#[cfg(unix)]
mod attack_host_command_resolution;
#[cfg(unix)]
mod attack_host_command_resolution_breaks;
mod attack_rb_resolution_budget;
mod binary_digests_are_memoised;
mod blast_names_what_a_change_reaches;
mod blast_reads_once_and_names_every_path;
mod blast_whole_file_has_no_sentinel_line;
mod bloat_and_intel_cli;
mod breaking_and_diff_check_cli;
mod budget_refusal_attack;
mod build_lsp_opt_in;
mod build_lsp_paths_are_anchored;
mod build_ms_is_the_locked_build;
mod caller_assets_over_stdin;
mod claude_config_dir;
mod claude_integration;
mod cli_cursor_and_blast_budget;
mod cli_daemon_socket_routing;
mod cli_json_contract;
mod cli_lazy_freshness_walk;
mod cli_session_attribution;
mod closed_pipe_is_not_a_panic;
mod common;
mod content_bearing_keys_are_published;
mod coverage_invariants;
mod crash_consistency;
mod cstyle_reuse_epoch;
mod daemon_storm_soak;
mod dead_tier_eligibility;
mod dependencies_attack;
mod dependencies_close_attack;
mod discovery_refusal_is_coverage_loss;
mod doc_drift_reports_stale_references;
mod doctor_gaps;
#[cfg(unix)]
mod doctor_host_registry_and_root;
mod doctor_reports_edge_confidence;
mod edge_confidence_and_namesakes_text;
mod every_command_is_in_the_presentation_stress;
mod every_test_target_declares_its_grammar_need;
mod export_write_security;
mod failure_class_gates;
mod file_liveness_reaches_every_artifact;
mod freshness_unification_and_stacked_checks;
mod fts_watermark_stream_hash_parity;
mod guide_blocks_through_the_binary;
mod head_stamp_skip;
mod honesty_summary_contract;
mod hook_conformance;
mod hotspots_are_churn_times_coupling;
mod impact_no_tests_flag;
mod incremental_equivalence;
mod interned_staging_parity;
mod kernel_defects;
mod lean_tcb_cli;
mod license_declarations_agree;
mod literals_take_a_hyphen_leading_query;
mod manifest_assets_parity;
mod manifest_is_written_once;
mod mcp_over_real_stdio;
mod member_access_shadowing;
mod min_rung_flag;
mod missing_index_diagnostics;
mod outside_index_and_leaf_answers;
mod over_limit_files_are_listed_not_lost;
mod package_manifest_parity;
mod partial_parses_are_a_coverage_bucket;
mod passive_diagnostics;
mod paths_answers_about_one_repository;
mod paths_answers_without_opening_a_store;
mod phase1_status_doctor_mcp;
mod prgate_bundle_cli;
// Both of its tests read Linux `/proc`; on other targets it would compile to
// nothing but unused helpers.
mod merge_queue_plan_cli;
mod merge_queue_train_cli;
#[cfg(target_os = "linux")]
mod process_inspection_hardening;
mod receiver_aware_shadowing_cli;
mod record_names_no_private_identity;
mod redirected_stdout_has_no_terminal_control_bytes;
mod refusal_freshness_parity_attack;
mod relative_db_anchor;
mod relative_root_attack;
mod repo_map_is_ranked_bounded_and_honest;
mod repo_scope_hardening;
mod resolution_rate_attack;
mod root_hint_subcommands;
mod schema_versions_manifest;
mod secret_paths_stay_out_of_answers_and_artifacts;
mod seed_stacked_collects_bases;
mod semantic_conflicts_cli;
mod shipped_skills_name_only_real_devmap_surface;
mod slice_pr_and_ast_envelopes;
mod small_native_stack;
mod sqlite_delta_reuse;
mod standalone_namespace;
mod state_discovery_contract;
mod status_names_budget_refused_files;
mod status_names_what_it_could_not_read;
mod status_reason_parity;
mod stream_sidecars_shed_extractions_parity;
mod suspects_names_the_commit;
mod test_code_graph_artifact;
mod test_concurrency;
mod test_extraction;
mod test_fanout_metric;
mod test_findings_suite;
mod test_generation_retention;
mod test_hardening;
mod test_persisted_cli;
mod test_preview;
mod test_process_recovery;
mod test_progress;
mod test_query;
mod test_scholarlm_findings;
mod test_socket_path;
mod test_store;
mod test_stress;
mod test_workspace;
#[cfg(unix)]
mod the_build_script_bounds_its_git_reads;
#[cfg(unix)]
mod the_build_script_watches_files_that_exist;
mod the_churn_window_is_an_artifact_input;
mod the_cli_envelope_names_its_repository;
mod the_map_reads_the_repository_inventory;
mod the_stat_cache_never_vouches_for_a_changed_file;
mod the_workspace_registry_stays_with_the_repository;
mod tsconfig_path_mapping;
mod unchanged_skip;
mod unify_cli_footers_and_daemon_routing;
mod userprofile_home_fallback;
mod walk_incomplete_text_output;
mod wire_budget_and_status_summary;
mod withheld_text_leaves_the_store;
mod worktree_stress_support;

/// Files that keep a process of their own, and why (see the file's header).
const ISOLATED: &[&str] = &[
    "an_ignore_file_binds_the_daemon",
    "daemon_envelope_freshness_cycles",
    "global_excludes_bind_the_daemon",
    "over_limit_daemon_agrees_with_build",
    "test_time_scale",
];

mod every_test_file_is_a_module {
    use std::collections::BTreeSet;

    #[test]
    fn every_test_file_is_a_module_or_isolated_and_declared() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
        let on_disk: BTreeSet<String> = std::fs::read_dir(&dir)
            .expect("tests/ is readable")
            .filter_map(|entry| {
                let path = entry.expect("a directory entry").path();
                (path.extension()? == "rs")
                    .then(|| path.file_stem().unwrap().to_string_lossy().into_owned())
            })
            .filter(|stem| stem != "it")
            .collect();
        let declared: BTreeSet<String> = include_str!("it.rs")
            .lines()
            .filter_map(|line| line.trim().strip_prefix("mod ")?.strip_suffix(';'))
            // `common` and `support_ignored` are shared helper directories
            // (tests/<name>/mod.rs), loaded once for the binary. They are not
            // tests/*.rs files, so they are not part of the on-disk set.
            .filter(|name| !matches!(*name, "common" | "support_ignored"))
            .map(str::to_string)
            .collect();
        let isolated: BTreeSet<String> = super::ISOLATED
            .iter()
            .map(|name| name.to_string())
            .collect();
        let manifest =
            std::fs::read_to_string(dir.join("../Cargo.toml")).expect("Cargo.toml is readable");
        let targets: BTreeSet<String> = manifest
            .split("[[test]]")
            .skip(1)
            .filter_map(|block| {
                let line = block.lines().find(|l| l.trim_start().starts_with("name"))?;
                Some(line.split('"').nth(1)?.to_string())
            })
            .filter(|name| name != "it")
            .collect();
        // A parse that found nothing would make this vacuous.
        assert!(
            declared.len() + isolated.len() >= 78,
            "found {} modules",
            declared.len()
        );
        let expected: BTreeSet<String> = declared.union(&isolated).cloned().collect();
        assert_eq!(
            on_disk, expected,
            "tests/*.rs and the modules declared in tests/it.rs disagree: add a `mod` line, or list the file in ISOLATED and give it a [[test]] entry"
        );
        assert_eq!(
            targets, isolated,
            "ISOLATED and the [[test]] entries in Cargo.toml disagree"
        );
    }
}
