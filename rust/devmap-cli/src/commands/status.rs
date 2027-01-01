use devmap_store::Store;

use crate::cli::Cli;
use crate::daemon_client::{try_query, DaemonQueryOutcome};
use crate::output::{emit_json, sanitize_terminal_text};
use crate::{on_command_stack, write_stdout_raw};

#[derive(clap::Args)]
#[group(id = "Status")]
pub(crate) struct Args {
    /// When `rebuild_required`, run a bounded `devmap build` before answering.
    ///
    /// Distinct from `is_fresh`: source drift and pending edits stay
    /// report-only; only payload-obsolete and schema-behind auto-rebuild.
    #[arg(long)]
    pub(crate) auto_rebuild: bool,
    /// Omit per-file path lists inside `coverage_gaps` and `budget_refused`,
    /// returning only counts (`total`, `shown: 0`, `truncated`).
    #[arg(long)]
    pub(crate) summary: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        auto_rebuild,
        summary,
    } = args;
    let no_freshness_walk = cli.freshness_walk_disabled();
    if !*auto_rebuild {
        if let DaemonQueryOutcome::Answered(serde_json::Value::Object(mut payload)) = try_query(
            cli,
            serde_json::json!({
                "version": devmap_serve::PROTOCOL_VERSION,
                "cmd": "status",
                "summary": *summary,
                "no_freshness_walk": no_freshness_walk,
            }),
        ) {
            let db = cli.db();
            // `cache_sync` describes the answering daemon's background relay
            // sync (#199) and is meant for clients that talk to the socket
            // directly. The CLI's local path has no daemon to describe, and a
            // routed `status` must print what `--no-daemon` prints (#111).
            payload.remove("cache_sync");
            dedup_budget_refused_from_parse_failed(&mut payload);
            let generation_u32 = payload
                .get("generation_id")
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok());
            let generation_i64 = payload
                .get("generation_id")
                .and_then(serde_json::Value::as_i64);
            let search_index_damaged = payload
                .get("search_index_damaged")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            payload.insert(
                "db_path".into(),
                serde_json::json!(db.display().to_string()),
            );
            payload.insert(
                "artifacts".into(),
                serde_json::to_value(devmap_query::ArtifactCurrency::of(
                    devmap_query::ArtifactStamp::read(&devmap_query::artifact_stamp_path(&db))
                        .as_ref(),
                    generation_u32,
                ))?,
            );
            payload.insert("schema_outdated".into(), serde_json::json!(false));
            payload.insert(
                "schema_version".into(),
                serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
            );
            payload.insert(
                "expected_schema_version".into(),
                serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
            );
            payload.insert("capabilities".into(), kernel_capabilities());
            // Not in the daemon's answer, whose fields are a shared contract.
            // Tolerant, because the daemon answered for a damaged search index.
            if let Ok(store) = Store::open_read_only_with(
                &db,
                devmap_store::ReaderMemory::CURRENT.tolerating_full_text_damage(),
            ) {
                attach_older_text(&mut payload, &store);
            }
            attach_rebuild_fields(&mut payload, false);
            payload.extend(host_contract_fields(
                Some(devmap_store::CURRENT_SCHEMA_VERSION),
                generation_i64,
                search_index_damaged,
                false,
            ));
            attach_session_log_warning(&mut payload, &db);
            emit_status(cli, &serde_json::Value::Object(payload))?;
            return Ok(());
        }
    }
    // Answers even with no store, but never creates one. The client
    // treats a missing store as "not built yet"; creating it here made
    // that a race (see `Store::open_existing`).
    //
    // K3: the schema is probed *before* the store is opened, because
    // `Store::open` runs the migration chain under an exclusive
    // transaction from every open. This command used to rewrite the
    // schema of a store it was only asked to describe, silently, on the
    // one command a health check runs against a store it does not own.
    // Migrating is `build`'s job, where the caller asked for a write.
    let stored_schema = Store::stored_schema_version(cli.db())?;
    let Some(stored_schema) = stored_schema else {
        let root_hint = cli.root_hint();
        if cli.db.is_none() {
            match devmap_query::StackedStore::open_if_leased(&root_hint) {
                Ok(None) => {}
                Ok(Some(stacked)) => {
                    let st = stacked.status()?;
                    let base_path = std::path::PathBuf::from(&st.base_dir).join("base.sqlite");
                    // Skip walking the donor checkout; worktree freshness is
                    // evaluated by `evaluate_stacked_status` below.
                    let mut payload = store_status_fields_with_options(
                        stacked.base_store(),
                        &base_path,
                        *summary,
                        true,
                    )?;
                    payload.insert("schema_outdated".into(), serde_json::json!(false));
                    payload.insert(
                        "schema_version".into(),
                        serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
                    );
                    payload.insert(
                        "expected_schema_version".into(),
                        serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
                    );
                    payload.insert("capabilities".into(), kernel_capabilities());
                    attach_rebuild_fields(&mut payload, false);
                    let eval =
                        devmap_query::stacked::evaluate_stacked_status(&stacked, no_freshness_walk);
                    eval.apply_to_status_object(&mut payload, stacked.worktree_root(), true)?;
                    payload.extend(host_contract_fields(
                        Some(devmap_store::CURRENT_SCHEMA_VERSION),
                        payload
                            .get("generation_id")
                            .and_then(serde_json::Value::as_i64),
                        payload
                            .get("search_index_damaged")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false),
                        false,
                    ));
                    attach_session_log_warning(&mut payload, &cli.db());
                    emit_status(cli, &serde_json::Value::Object(payload))?;
                    return Ok(());
                }
                Err(err) => {
                    let err_reason = format!("stacked worktree store unreadable: {err:#}");
                    let mut payload = serde_json::json!({
                        "generation_id": serde_json::Value::Null,
                        "pending_count": 0,
                        "node_count": 0,
                        "edge_count": 0,
                        "is_fresh": false,
                        "source_freshness": devmap_query::contract::status_source_freshness(
                            None,
                            None,
                            Some(err_reason.clone()),
                        ),
                        "source_freshness_verified": serde_json::Value::Null,
                        "db_path": cli.db().display().to_string(),
                        "degraded_reason": err_reason,
                        "quarantined_count": 0,
                        "quarantined_paths": Vec::<String>::new(),
                        "coverage_gaps": serde_json::Value::Null,
                        "edge_resolution_source": serde_json::Value::Null,
                        "edge_confidence_mismatches": serde_json::Value::Null,
                        "resolution_rate": serde_json::Value::Null,
                        "schema_outdated": false,
                        "schema_version": serde_json::Value::Null,
                        "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
                        "capabilities": kernel_capabilities(),
                    });
                    if let Some(obj) = payload.as_object_mut() {
                        attach_rebuild_fields(obj, false);
                        attach_session_log_warning(obj, &cli.db());
                    }
                    extend_host_contract(&mut payload, None, None);
                    emit_status(cli, &payload)?;
                    return Ok(());
                }
            }
        }
        let missing_reason = "no devmap store at this path (run `devmap build`)";
        let mut payload = serde_json::json!({
            "generation_id": serde_json::Value::Null,
            "pending_count": 0,
            "node_count": 0,
            "edge_count": 0,
            "is_fresh": false,
            "source_freshness": devmap_query::contract::status_source_freshness(
                None,
                None,
                Some(missing_reason.to_string()),
            ),
            "source_freshness_verified": serde_json::Value::Null,
            "db_path": cli.db().display().to_string(),
            "degraded_reason": missing_reason,
            "quarantined_count": 0,
            "quarantined_paths": Vec::<String>::new(),
            // `null`, never three empty lists. Nothing was measured
            // here — there is no store to measure — and an empty
            // inventory is the answer of a build that read everything.
            "coverage_gaps": serde_json::Value::Null,
            "edge_resolution_source": serde_json::Value::Null,
            "edge_confidence_mismatches": serde_json::Value::Null,
            // Nothing was measured — same rule as coverage_gaps.
            "resolution_rate": serde_json::Value::Null,
            "schema_outdated": false,
            "schema_version": serde_json::Value::Null,
            "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
            // A property of the binary, not of the store — so it is
            // answered even here, where there is no store. This is the
            // exit the seam's own probe takes.
            "capabilities": kernel_capabilities(),
        });
        if let Some(obj) = payload.as_object_mut() {
            attach_rebuild_fields(obj, false);
            attach_session_log_warning(obj, &cli.db());
        }
        extend_host_contract(&mut payload, None, None);
        emit_status(cli, &payload)?;
        return Ok(());
    };
    if stored_schema != devmap_store::CURRENT_SCHEMA_VERSION {
        let version = stored_schema;
        let migratable = Store::schema_is_migratable(version);
        let schema_reason = if version == devmap_store::PYTHON_INDEX_SCHEMA_VERSION {
            format!(
                "store schema is {version}: this is the Python engine's database \
                 (`.devcouncil/codeintel/index.sqlite`), not a devmap store, and \
                 this kernel cannot convert it — point `--db` at `devmap.sqlite` \
                 (this binary speaks {})",
                devmap_store::CURRENT_SCHEMA_VERSION
            )
        } else if version > devmap_store::CURRENT_SCHEMA_VERSION {
            format!(
                "store schema is {version}, newer than the {} this binary speaks; \
                 install a matching or newer devmap binary",
                devmap_store::CURRENT_SCHEMA_VERSION
            )
        } else if devmap_store::SKIPPED_SCHEMA_VERSIONS.contains(&version) {
            format!(
                "store schema is {version}, this binary speaks {}. {}",
                devmap_store::CURRENT_SCHEMA_VERSION,
                devmap_store::RecoveryAction::replace_unreleased_store(version).summary
            )
        } else if migratable {
            format!(
                "store schema is {version}, this binary speaks {}; \
                 run `devmap build` to migrate it",
                devmap_store::CURRENT_SCHEMA_VERSION
            )
        } else {
            format!(
                "store schema is {version}, unsupported by this binary (which speaks {})",
                devmap_store::CURRENT_SCHEMA_VERSION
            )
        };
        let mut payload = serde_json::json!({
            "generation_id": serde_json::Value::Null,
            "pending_count": 0,
            "node_count": 0,
            "edge_count": 0,
            "is_fresh": false,
            "source_freshness": devmap_query::contract::status_source_freshness(
                None,
                None,
                Some(schema_reason.clone()),
            ),
            "source_freshness_verified": serde_json::Value::Null,
            "db_path": cli.db().display().to_string(),
            // `user_version = 2` is the Python engine's `index.sqlite`, a
            // schema this kernel has no migration for. `devmap build`
            // against it already refuses by name (the store's own
            // message); telling `status` readers to run it is advice
            // that cannot work, for a file the other command names.
            "degraded_reason": schema_reason,
            "quarantined_count": 0,
            "quarantined_paths": Vec::<String>::new(),
            // Same reason as the no-store case: this binary refused to
            // read the store, so it measured nothing.
            "coverage_gaps": serde_json::Value::Null,
            "edge_resolution_source": serde_json::Value::Null,
            "edge_confidence_mismatches": serde_json::Value::Null,
            // Store refused — nothing measured, not a zero rate.
            "resolution_rate": serde_json::Value::Null,
            "schema_outdated": true,
            "schema_version": version,
            "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
            "capabilities": kernel_capabilities(),
        });
        if let Some(obj) = payload.as_object_mut() {
            // Only migratable schema-behind auto-rebuilds; a newer or
            // Python store cannot be fixed by `devmap build`.
            attach_rebuild_fields(obj, migratable);
            attach_session_log_warning(obj, &cli.db());
        }
        if *auto_rebuild
            && payload
                .get("rebuild_required")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        {
            match run_auto_rebuild(cli) {
                Ok(()) => {
                    // Re-enter status after a successful migrate.
                    // Avoid recursion through clap: re-open below by
                    // falling through is awkward; re-exec status.
                    let exe = std::env::current_exe()?;
                    let mut cmd = std::process::Command::new(exe);
                    if cli.json {
                        cmd.arg("--json")
                            .arg("--max-json-bytes")
                            .arg(cli.max_json_bytes.to_string());
                    }
                    cmd.arg("--db").arg(cli.db());
                    if no_freshness_walk {
                        cmd.arg("--no-freshness-walk");
                    }
                    cmd.arg("status");
                    if *summary {
                        cmd.arg("--summary");
                    }
                    let out = cmd.output()?;
                    write_stdout_raw(format_args!("{}", String::from_utf8_lossy(&out.stdout)));
                    return Ok(());
                }
                Err(err) => {
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("auto_rebuild_error".into(), serde_json::json!(err));
                    }
                }
            }
        }
        extend_host_contract(&mut payload, Some(version), None);
        emit_status(cli, &payload)?;
        return Ok(());
    }
    // A store whose only fault is its full-text index may be unopenable by the
    // strict read (a damaged `nodes_fts_config` page fails the index's own
    // constructor), and `status` used to exit 1 with no JSON there, which a
    // host reading readiness cannot use. The tolerant open is for exactly this:
    // everything but search still answers, and the damage is reported below
    // rather than refused. The tolerance is only as wide as what the open checks:
    // damage the schema check does not read (table pages beyond `sqlite_master`
    // and `table_info`) can coexist with the index's and still open, and then the
    // reason's `devmap repair --fts` rebuilds the index without curing it (the
    // repair itself failing on config or data page damage is ft-72758783). Damage
    // the schema check can see in another table still fails the open, here as before.
    let mut auto_rebuilt = false;
    let opened = match Store::open_existing(cli.db()) {
        Err(error) if Store::sqlite_error_is_full_text_damage(&error) => {
            Some(Store::open_read_only_with(
                cli.db(),
                devmap_store::ReaderMemory::CURRENT.tolerating_full_text_damage(),
            )?)
        }
        Err(error) if Store::missing_declared_indexes(&error).is_some() => {
            let missing_indexes = Store::missing_declared_indexes(&error)
                .unwrap_or_default()
                .to_vec();
            let mut payload = serde_json::json!({
                "generation_id": serde_json::Value::Null,
                "pending_count": 0,
                "node_count": 0,
                "edge_count": 0,
                "is_fresh": false,
                "db_path": cli.db().display().to_string(),
                "degraded_reason": error.to_string(),
                "missing_indexes": missing_indexes,
                "quarantined_count": 0,
                "quarantined_paths": Vec::<String>::new(),
                "coverage_gaps": serde_json::Value::Null,
                "edge_resolution_source": serde_json::Value::Null,
                "edge_confidence_mismatches": serde_json::Value::Null,
                "resolution_rate": serde_json::Value::Null,
                "schema_outdated": false,
                "schema_version": stored_schema,
                "expected_schema_version": devmap_store::CURRENT_SCHEMA_VERSION,
                "capabilities": kernel_capabilities(),
            });
            if let Some(obj) = payload.as_object_mut() {
                attach_rebuild_fields(obj, false);
                attach_session_log_warning(obj, &cli.db());
            }
            if *auto_rebuild
                && payload
                    .get("rebuild_required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
            {
                match run_auto_rebuild(cli) {
                    Ok(()) => {
                        auto_rebuilt = true;
                        Store::open_existing(cli.db())?
                    }
                    Err(err) => {
                        if let Some(obj) = payload.as_object_mut() {
                            obj.insert("auto_rebuild_error".into(), serde_json::json!(err));
                            obj.extend(host_contract_fields(
                                Some(stored_schema),
                                None,
                                false,
                                true,
                            ));
                        }
                        emit_status(cli, &payload)?;
                        return Ok(());
                    }
                }
            } else {
                if let Some(obj) = payload.as_object_mut() {
                    obj.extend(host_contract_fields(Some(stored_schema), None, false, true));
                }
                emit_status(cli, &payload)?;
                return Ok(());
            }
        }
        other => other?,
    };
    let Some(store) = opened else {
        anyhow::bail!(
            "the devmap store at {} vanished between the schema probe and the read",
            cli.db().display()
        );
    };
    if cli.db.is_none() {
        store.validate_repo_root(&cli.root_hint())?;
    }
    let mut payload =
        store_status_fields_with_options(&store, &cli.db(), *summary, no_freshness_walk)?;
    payload.insert("schema_outdated".into(), serde_json::json!(false));
    payload.insert("schema_version".into(), serde_json::json!(stored_schema));
    payload.insert(
        "expected_schema_version".into(),
        serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
    );
    payload.insert("capabilities".into(), kernel_capabilities());
    attach_rebuild_fields(&mut payload, false);
    if auto_rebuilt {
        payload.insert("auto_rebuilt".into(), serde_json::json!(true));
    }
    if *auto_rebuild
        && payload
            .get("rebuild_required")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    {
        match run_auto_rebuild(cli) {
            Ok(()) => {
                // Refresh fields after rebuild.
                if let Some(store) = Store::open_existing(cli.db())? {
                    payload = store_status_fields_with_options(
                        &store,
                        &cli.db(),
                        *summary,
                        no_freshness_walk,
                    )?;
                    payload.insert("schema_outdated".into(), serde_json::json!(false));
                    payload.insert("schema_version".into(), serde_json::json!(stored_schema));
                    payload.insert(
                        "expected_schema_version".into(),
                        serde_json::json!(devmap_store::CURRENT_SCHEMA_VERSION),
                    );
                    payload.insert("capabilities".into(), kernel_capabilities());
                    attach_rebuild_fields(&mut payload, false);
                    payload.insert("auto_rebuilt".into(), serde_json::json!(true));
                }
            }
            Err(err) => {
                payload.insert("auto_rebuild_error".into(), serde_json::json!(err));
            }
        }
    }
    payload.extend(host_contract_fields(
        Some(stored_schema),
        payload
            .get("generation_id")
            .and_then(serde_json::Value::as_i64),
        payload
            .get("search_index_damaged")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        false,
    ));
    attach_session_log_warning(&mut payload, &cli.db());
    emit_status(cli, &serde_json::Value::Object(payload))?;
    Ok(())
}

fn with_status_index_health(payload: &serde_json::Value) -> serde_json::Value {
    let mut cloned = payload.clone();
    if let Some(obj) = cloned.as_object_mut() {
        let schema_relation = obj
            .get("schema_relation")
            .and_then(serde_json::Value::as_str);
        let has_store = schema_relation != Some("missing");
        let schema_outdated = obj
            .get("schema_outdated")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
            || matches!(
                schema_relation,
                Some("foreign" | "newer" | "upgradeable" | "unsupported")
            );
        let generation_id = obj
            .get("generation_id")
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        let is_fresh = obj
            .get("is_fresh")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let search_index_damaged = obj
            .get("search_index_damaged")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let rebuild_required = obj
            .get("rebuild_required")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let degraded_reason = obj
            .get("degraded_reason")
            .and_then(serde_json::Value::as_str);
        let (derived_state, derived_recovery) = devmap_query::contract::status_index_health(
            has_store,
            schema_outdated,
            generation_id,
            is_fresh,
            search_index_damaged,
            rebuild_required,
            degraded_reason,
            None,
        );
        let derived_recovery_val =
            derived_recovery.and_then(|action| serde_json::to_value(action).ok());
        let existing_state = obj
            .get("index_state")
            .and_then(serde_json::Value::as_str)
            .and_then(devmap_query::contract::parse_index_state);
        let existing_recovery = obj
            .get("recovery_action")
            .filter(|v| v.is_object())
            .cloned();
        let (final_state, final_recovery) = match existing_state {
            Some(prev_state) => {
                let prev_rank = devmap_query::contract::index_state_rank(prev_state);
                let derived_rank = devmap_query::contract::index_state_rank(derived_state);
                if derived_rank > prev_rank {
                    (derived_state, derived_recovery_val.or(existing_recovery))
                } else if derived_rank == prev_rank {
                    if prev_state.is_ready() {
                        (devmap_store::IndexState::Ready, None)
                    } else {
                        (prev_state, existing_recovery.or(derived_recovery_val))
                    }
                } else {
                    (prev_state, existing_recovery.or(derived_recovery_val))
                }
            }
            None => (derived_state, derived_recovery_val),
        };
        obj.insert(
            "index_state".into(),
            serde_json::to_value(final_state).unwrap_or_else(|_| serde_json::json!("degraded")),
        );
        if !final_state.is_ready() {
            if let Some(val) = final_recovery {
                obj.insert("recovery_action".into(), val);
            } else {
                obj.remove("recovery_action");
            }
        } else {
            obj.remove("recovery_action");
        }
    }
    cloned
}

fn emit_status(cli: &Cli, payload: &serde_json::Value) -> anyhow::Result<()> {
    let mut payload = with_status_index_health(payload);
    // `null` is "not known": no store, one of another schema, one that cannot
    // be read. Every answer has the fields, so a script that waits for `false`
    // does not take a missing one for it.
    if let Some(fields) = payload.as_object_mut() {
        for field in ["older_text_pending", "older_text_waits_for"] {
            fields.entry(field).or_insert(serde_json::Value::Null);
        }
    }
    if cli.json {
        emit_json(cli, &payload)
    } else {
        for line in render_status_text(&payload).lines() {
            outln!("{line}");
        }
        Ok(())
    }
}

fn capped_sanitized(text: &str, max_chars: usize) -> String {
    let clean = sanitize_terminal_text(text.trim());
    let mut chars = clean.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}… (full detail: --json)", head.trim_end())
    } else {
        head
    }
}

/// Render a compact, bounded (< 2 KiB), terminal-sanitized text summary of
/// `devmap status` for human and agent interactive use.
fn render_status_text(payload: &serde_json::Value) -> String {
    let query_ready = payload["query_ready"].as_bool().unwrap_or(false);
    let reader_ready = payload["reader_ready"].as_bool().unwrap_or(false);
    let schema_relation =
        sanitize_terminal_text(payload["schema_relation"].as_str().unwrap_or("unknown"));
    let schema_ver = match payload["schema_version"].as_i64() {
        Some(v) => format!("v{v}"),
        None => "none".to_string(),
    };
    let expected_ver = payload["expected_schema_version"]
        .as_i64()
        .map(|v| format!("v{v}"))
        .unwrap_or_else(|| "unknown".to_string());

    let mut lines = Vec::new();
    lines.push(format!(
        "status: {} (reader_ready={reader_ready}, schema={schema_ver} {schema_relation}, expected={expected_ver})",
        if query_ready { "ready" } else { "not ready" }
    ));

    let generation = payload["generation_id"]
        .as_u64()
        .map(|g| g.to_string())
        .unwrap_or_else(|| "none".to_string());
    let nodes = payload["node_count"].as_u64().unwrap_or(0);
    let edges = payload["edge_count"].as_u64().unwrap_or(0);
    let pending = payload["pending_count"].as_u64().unwrap_or(0);
    lines.push(format!(
        "generation: {generation}  nodes: {nodes}  edges: {edges}  pending: {pending}"
    ));

    if let Some(db_path) = payload["db_path"].as_str() {
        let stacked = if payload
            .get("stacked")
            .is_some_and(serde_json::Value::is_object)
        {
            " (stacked)"
        } else {
            ""
        };
        lines.push(format!(
            "store: {}{stacked}",
            capped_sanitized(db_path, 200)
        ));
    }

    let is_fresh = payload["is_fresh"].as_bool().unwrap_or(false);
    let sf = &payload["source_freshness"];
    let sf_state = match sf.get("fresh").and_then(serde_json::Value::as_bool) {
        Some(true) => "fresh",
        Some(false) => "stale",
        None => "unverified",
    };
    let sf_reason = sf
        .get("reason")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|r| format!(" — {}", capped_sanitized(r, 200)))
        .unwrap_or_default();
    lines.push(format!(
        "freshness: {sf_state} (is_fresh={is_fresh}){sf_reason}"
    ));

    let rebuild_required = payload["rebuild_required"].as_bool().unwrap_or(false);
    let rebuild_reason = payload["rebuild_reason"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|r| format!(" ({})", capped_sanitized(r, 180)))
        .unwrap_or_default();
    let auto_rebuilt = if payload["auto_rebuilt"].as_bool().unwrap_or(false) {
        " [auto_rebuilt]"
    } else {
        ""
    };
    let auto_rebuild_err = payload["auto_rebuild_error"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|e| format!("; auto_rebuild_error: {}", capped_sanitized(e, 160)))
        .unwrap_or_default();
    lines.push(format!(
        "rebuild: {}{rebuild_reason}{auto_rebuilt}{auto_rebuild_err}",
        if rebuild_required {
            "required"
        } else {
            "not required"
        }
    ));

    if let Some(gaps) = payload
        .get("coverage_gaps")
        .and_then(serde_json::Value::as_object)
    {
        let bucket_total = |key: &str| -> u64 {
            gaps.get(key)
                .and_then(|b| b.get("total"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0)
        };
        let parse_failed = bucket_total("parse_failed");
        let pattern_recovered = bucket_total("pattern_recovered");
        let discovery_refused = bucket_total("discovery_refused");
        let budget_refused = payload
            .get("budget_refused")
            .and_then(|b| b.get("total"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        if parse_failed == 0
            && pattern_recovered == 0
            && discovery_refused == 0
            && budget_refused == 0
        {
            lines.push("coverage_gaps: none".to_string());
        } else {
            lines.push(format!(
                "coverage_gaps: parse_failed={parse_failed}, pattern_recovered={pattern_recovered}, discovery_refused={discovery_refused}, budget_refused={budget_refused} (details: devmap status --json)"
            ));
        }
    } else {
        lines.push("coverage_gaps: unmeasured".to_string());
    }

    let quarantined = payload["quarantined_count"].as_u64().unwrap_or(0);
    if quarantined > 0 {
        lines.push(format!("quarantined: {quarantined} path(s)"));
    }

    if payload["search_index_damaged"].as_bool().unwrap_or(false) {
        lines.push("search_index: damaged".to_string());
    }

    if payload["older_text_pending"].as_bool().unwrap_or(false) {
        let waits_for = payload["older_text_waits_for"]
            .as_str()
            .map(|why| format!(" (waits: {why})"))
            .unwrap_or_default();
        lines.push(format!(
            "older_text: may still hold text an earlier version stored; run `devmap build`{waits_for}"
        ));
    }

    if let Some(reason) = payload["degraded_reason"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("degraded: {}", capped_sanitized(reason, 240)));
    }

    if let Some(warn) = payload["session_log_warning"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push(format!("session_log: {}", capped_sanitized(warn, 160)));
    }

    lines.join("\n")
}

/// The store fields `devmap status` reports, as one object.
///
/// One owner, because two callers ask for them now: `status` itself, and the
/// build that writes the artifacts, which embeds them so the seam does not have
/// to spawn a third process to learn what the store it just wrote looks like.
/// The schema keys are *not* here — they come from a probe `status` runs before
/// it opens the store at all, and a build has already opened it.
///
/// What this kernel can be asked to do, read out of its own parser.
///
/// The seam used to learn this by running `devmap manifest --help` and
/// `devmap build --help` and grepping the output — two extra process launches
/// (~140 ms each, measured) per `dev map`, on top of the `status` probe it
/// already runs to rank candidate binaries. `status` is the probe that has to
/// happen anyway, so it is the one that should answer.
///
/// Derived from clap's command tree rather than asserted, because a hand-written
/// `true` is a claim that drifts the moment a flag is renamed: this cannot
/// declare a flag the binary does not actually accept. A kernel too old to carry
/// this key declares nothing, and the seam falls back to the `--help` probe —
/// "no evidence" must not read as "does not support it".
fn kernel_capabilities() -> serde_json::Value {
    on_command_stack(|| {
        use clap::CommandFactory;
        let command = Cli::command();
        let accepts = |subcommand: &str, flag: &str| -> bool {
            command
                .get_subcommands()
                .find(|candidate| candidate.get_name() == subcommand)
                .is_some_and(|candidate| {
                    candidate
                        .get_arguments()
                        .any(|argument| argument.get_long() == Some(flag))
                })
        };
        let has_command = |subcommand: &str| -> bool {
            command
                .get_subcommands()
                .any(|candidate| candidate.get_name() == subcommand)
        };
        // All three or none: a kernel accepting only some of the digests would need
        // the read-modify-write path for the rest, and running both is strictly
        // worse than running one.
        let stamp_flags = ["generated-head", "indexed-hash", "content-fingerprint"]
            .iter()
            .all(|flag| accepts("manifest", flag));
        serde_json::json!({
            "status": has_command("status"),
            "search": has_command("search"),
            "explore": has_command("explore"),
            "impact": has_command("impact"),
            "trace": has_command("trace"),
            "affected": has_command("affected"),
            // Named for the host query kind (devmap.QueryAskEvidence), which
            // runs `ask --evidence`: a host checks this before asking.
            "ask_evidence": accepts("ask", "evidence"),
            "diagnostics": has_command("diagnostics"),
            "slice_pr": has_command("slice-pr"),
            "access": has_command("access"),
            "writers": has_command("writers"),
            "repo_map": has_command("repo-map"),
            "blast": has_command("blast"),
            "suspects": has_command("suspects"),
            "skeleton": has_command("skeleton"),
            "literals": has_command("literals"),
            "doc_drift": has_command("doc-drift"),
            "routes": has_command("routes"),
            "api_impact": has_command("api-impact"),
            "cypher": has_command("cypher"),
            "preview": has_command("preview"),
            "html": has_command("html"),
            "seed": has_command("seed"),
            "manifest_graph_output": accepts("manifest", "graph-output"),
            "manifest_repo_map_only": accepts("manifest", "repo-map-only"),
            "manifest_stamp_flags": stamp_flags,
            "build_manifest": accepts("build", "manifest"),
            "build_repo_map": accepts("build", "repo-map"),
        })
    })
}

/// Stable compatibility fields for process hosts such as Manvi and GitPulse.
///
/// `status` intentionally exits successfully for incompatible stores so a host
/// can inspect this contract before deciding whether to invoke a query. These
/// fields therefore carry readiness explicitly rather than making exit status
/// stand in for schema negotiation.
fn host_contract_fields(
    stored_schema: Option<i32>,
    generation_id: Option<i64>,
    search_index_damaged: bool,
    missing_indexes: bool,
) -> serde_json::Map<String, serde_json::Value> {
    let relation = match stored_schema {
        None => "missing",
        Some(version) if version == devmap_store::CURRENT_SCHEMA_VERSION => "current",
        Some(version) if version == devmap_store::PYTHON_INDEX_SCHEMA_VERSION => "foreign",
        Some(version) if version > devmap_store::CURRENT_SCHEMA_VERSION => "newer",
        Some(version) if Store::schema_is_migratable(version) => "upgradeable",
        Some(_) => "unsupported",
    };
    let reader_ready = relation == "current" && !missing_indexes;
    serde_json::Map::from_iter([
        (
            "host_contract_version".into(),
            serde_json::json!(devmap_query::contract::HOST_CONTRACT_VERSION),
        ),
        (
            "binary_version".into(),
            serde_json::json!(env!("CARGO_PKG_VERSION")),
        ),
        ("schema_relation".into(), serde_json::json!(relation)),
        ("reader_ready".into(), serde_json::json!(reader_ready)),
        (
            "query_ready".into(),
            // A store whose search index is unreadable or incomplete answers
            // `search` with an error or a silent subset, so it is not ready to be
            // queried however current its schema; `degraded_reason` says why.
            serde_json::json!(reader_ready && generation_id.is_some() && !search_index_damaged),
        ),
        (
            "content_bearing_keys".into(),
            serde_json::json!(devmap_query::CONTENT_BEARING_KEYS),
        ),
        (
            "path_keys".into(),
            serde_json::json!(devmap_query::PATH_KEYS),
        ),
        (
            "snapshot_files".into(),
            serde_json::json!(devmap_store::snapshot_files()),
        ),
    ])
}

fn extend_host_contract(
    value: &mut serde_json::Value,
    stored_schema: Option<i32>,
    generation_id: Option<i64>,
) {
    if let Some(fields) = value.as_object_mut() {
        fields.extend(host_contract_fields(
            stored_schema,
            generation_id,
            false,
            false,
        ));
    }
}

/// The daemon-answered half of the `budget_refused` deduplication the local
/// path does in [`store_status_fields_with_summary`]: drop budget-refused rows
/// from `coverage_gaps.parse_failed` and recount it, so a status routed through
/// the daemon names each file once, as a local one does.
fn dedup_budget_refused_from_parse_failed(
    payload: &mut serde_json::Map<String, serde_json::Value>,
) {
    let refused_total = payload
        .get("budget_refused")
        .and_then(|value| value.get("total"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    if refused_total == 0 {
        return;
    }
    let Some(parse_failed) = payload
        .get_mut("coverage_gaps")
        .and_then(|gaps| gaps.get_mut("parse_failed"))
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    let non_budget_total = parse_failed
        .get("total")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
        .saturating_sub(refused_total);
    let prefix = devmap_extract::model::BUDGET_REFUSAL_PREFIX;
    let Some(paths) = parse_failed
        .get_mut("paths")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    paths.retain(|row| {
        !row.get("reason")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|r| r.starts_with(prefix))
    });
    let shown = paths.len() as u64;
    parse_failed.insert("shown".into(), serde_json::json!(shown));
    parse_failed.insert("total".into(), serde_json::json!(non_budget_total));
    parse_failed.insert(
        "truncated".into(),
        serde_json::json!(non_budget_total > shown),
    );
}

pub(crate) fn store_status_fields(
    store: &Store,
    db: &std::path::Path,
) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    store_status_fields_with_options(store, db, false, false)
}

pub(crate) fn store_status_fields_with_options(
    store: &Store,
    db: &std::path::Path,
    summary: bool,
    no_freshness_walk: bool,
) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
    let status = if no_freshness_walk {
        store.status_without_freshness_walk(&db.display().to_string())?
    } else {
        store.status(&db.display().to_string())?
    };
    // K-A2: the graph's own degradation belongs in the answer a health check
    // reads.
    //
    // `freshness_degraded_reason` describes the *index* — no generation
    // persisted, paths stuck in the retry queue — and said nothing about a
    // generation built from a corpus the extractor could not read in full. That
    // is how a repository whose only caller of a symbol was refused for being
    // oversized reported `degraded_reason: null` while both artifacts of the
    // same build carried `graph_degraded: true`. Both degradations can hold at
    // once and neither may shadow the other, so they are joined with
    // `devmap_analyze::combine_reasons`, the same joiner the analysis uses for
    // its own pair.
    // The join itself lives in `devmap_serve::store_degraded_reason`, shared
    // with the daemon's `status`. The budget listing is read here too because
    // this payload also renders it as `budget_refused`.
    let budget_refused = store.latest_budget_refusals()?;
    let degraded_reason =
        devmap_serve::store_degraded_reason(store, &status, budget_refused.as_ref())?;
    let budget_refused_json = budget_refused.as_ref().map(|sample| {
        if summary {
            serde_json::json!({
                "total": sample.total,
                "shown": 0,
                "truncated": sample.total > 0,
                "paths": [],
            })
        } else {
            serde_json::json!({
                "total": sample.total,
                "shown": sample.shown.len(),
                "truncated": sample.truncated(),
                "paths": sample.shown.iter().map(|row| serde_json::json!({
                    "path": row.path,
                    "reason": row.reason,
                })).collect::<Vec<_>>(),
            })
        }
    });
    // Deduplicate `budget_refused` rows out of `coverage_gaps.parse_failed` so
    // the same files are not emitted twice in one status payload.
    let mut coverage_gaps = devmap_serve::coverage_gaps_json_with_summary(&status, summary);
    if let Some(sample) = budget_refused.as_ref().filter(|s| s.total > 0) {
        if let Some(parse_failed) = coverage_gaps
            .get_mut("parse_failed")
            .and_then(serde_json::Value::as_object_mut)
        {
            let prefix = devmap_extract::model::BUDGET_REFUSAL_PREFIX;
            let non_budget_total = status
                .coverage_gaps
                .parse_failed
                .total
                .saturating_sub(sample.total);
            if let Some(paths) = parse_failed
                .get_mut("paths")
                .and_then(serde_json::Value::as_array_mut)
            {
                paths.retain(|row| {
                    !row.get("reason")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|r| r.starts_with(prefix))
                });
                let shown = paths.len();
                parse_failed.insert("shown".into(), serde_json::json!(shown));
                parse_failed.insert("total".into(), serde_json::json!(non_budget_total));
                parse_failed.insert(
                    "truncated".into(),
                    serde_json::json!(non_budget_total > shown),
                );
            }
        }
    }
    let serde_json::Value::Object(mut fields) = serde_json::json!({
        "generation_id": status.latest_generation,
        "pending_count": status.pending_count,
        "node_count": status.node_count,
        "edge_count": status.edge_count,
        // K-A6: one owner for this rule, shared with the daemon's `status`.
        // Computing it here as `pending_count == 0` is what let a store with no
        // generation at all report as current.
        "is_fresh": devmap_serve::index_is_fresh(&status),
        "source_freshness": devmap_query::contract::status_source_freshness(
            status.source_freshness,
            status.latest_generation,
            degraded_reason.clone(),
        ),
        "source_freshness_verified": status.source_freshness,
        "analyzer_freshness": status.analyzer_freshness,
        "db_path": status.db_path,
        "degraded_reason": degraded_reason,
        // The structured half of the head clause in `degraded_reason`: the
        // commit the generation was built from, `"unavailable"` when git could
        // not say, `null` with no generation. Same field as the daemon's.
        "head_sha": status.head_sha,
        // The structured half of the full-text clause in `degraded_reason`,
        // reused from `status_snapshot` so status runs at most one FTS5 check
        // per call: a reader must not parse prose to learn that `search` will
        // fail.
        "search_index_damaged": status.search_index_damaged,
        // Whether the index was made from this checkout's files. A reader that
        // decides by the index, and not only answers from it, needs it: the store's
        // other claims come from whoever made the file.
        "index_origin": status.index_origin.to_json(),
        "delta": status.source_delta.as_ref().map(devmap_serve::source_delta_json),
        "quarantined_count": status.quarantined_count,
        // K1(g): naming the stuck paths is what makes a degraded status
        // actionable — "64 path(s) exceeded the retry threshold" told an
        // operator nothing about which 64.
        "quarantined_paths": status.quarantined_paths,
        // The same argument, one surface over. `degraded_reason` has always
        // carried "2 file(s) failed to parse, 1 recovered by pattern, 1 refused
        // by discovery" and never a single path, so an operator could not tell
        // a correct refusal — this repository's is a 30.6 MB vendored
        // `parser.c` against a 1 MiB ceiling — from a broken one without
        // opening the database. Rendered by `devmap_serve::coverage_gaps_json`,
        // shared with the daemon's own `status`.
        // Built from the typed `devmap_store::CoverageGapSummary` (through
        // `coverage_gaps_json_with_summary`), with budget refusals deduplicated.
        "coverage_gaps": coverage_gaps,
        "policy_rule_set": status.policy_rule_set,
        "policy_stamp_current": status.policy_stamp_current,
        // The budget-refused subset of `coverage_gaps.parse_failed`, capped
        // with its total. `null` when no generation was measured; `total: 0`
        // is a measurement.
        "budget_refused": budget_refused_json,
        // Whether this generation's edges carry the evidence the resolver
        // recorded, or a reconstruction standing in for one it never stored.
        // `null` when there is no generation or it holds no edges — which is
        // "nothing to say", not "reconstructed".
        "edge_resolution_source": store
            .latest_edge_resolution_source()?
            .map(|source| source.label()),
        // The read-side half of the honesty invariant: stored edges whose
        // confidence contradicts the resolution kind recorded for them. On the
        // way in `ResolvedEdge::resolved` makes the two agree; this reads them
        // back separately and counts the rows that no longer do. Counted in
        // SQL because this is a fresh process per call and must not build the
        // edge index for one number. `null` with no generation; 0 is a
        // measurement, never a default.
        "edge_confidence_mismatches": store.edge_confidence_mismatches()?,
        // Same object `devmap build` prints: persisted on the generation, not
        // recomputed. `null` when absent (no generation, or a summary written
        // before the field existed) — unexplained is not zero.
        "resolution_rate": store.latest_resolution_rate()?,
        // Whether `repo_map.json` / `code_graph.json` were written from this
        // generation. A plain `build` advances the store and writes neither,
        // so a consumer reading the files directly needs this to tell an older
        // artifact from a current one. Read from the sidecar, never the files.
        "artifacts": devmap_query::ArtifactCurrency::of(
            devmap_query::ArtifactStamp::read(&devmap_query::artifact_stamp_path(db)).as_ref(),
            status.latest_generation,
        ),
    }) else {
        unreachable!("json! of an object literal is an object")
    };
    attach_older_text(&mut fields, store);
    Ok(fields)
}

/// Whether text that an earlier extractor stored, and this one withholds, may
/// still be in the file, and why a build could not take it out now: `null` when
/// the next one can. A store that cannot be asked gets neither field here, and
/// [`emit_status`] says so.
fn attach_older_text(payload: &mut serde_json::Map<String, serde_json::Value>, store: &Store) {
    let Ok(pending) = store.may_hold_older_text() else {
        return;
    };
    let waits_for = if pending {
        store
            .older_text_waits_for()
            .unwrap_or_else(|error| Some(error.to_string()))
    } else {
        None
    };
    payload.insert("older_text_pending".into(), serde_json::json!(pending));
    payload.insert("older_text_waits_for".into(), serde_json::json!(waits_for));
}

/// `rebuild_required` / `rebuild_reason` — distinct from `is_fresh`.
///
/// Source drift and pending edits make an index stale without wanting an
/// automatic SessionStart rebuild; payload-obsolete and schema-behind do.
fn attach_rebuild_fields(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    schema_outdated: bool,
) {
    let degraded = fields
        .get("degraded_reason")
        .and_then(serde_json::Value::as_str);
    let reason = devmap_serve::rebuild_required_reason(degraded, schema_outdated);
    fields.insert(
        "rebuild_required".into(),
        serde_json::json!(reason.is_some()),
    );
    fields.insert(
        "rebuild_reason".into(),
        match reason {
            Some(r) => serde_json::json!(r),
            None => serde_json::Value::Null,
        },
    );
}

fn attach_session_log_warning(
    fields: &mut serde_json::Map<String, serde_json::Value>,
    db: &std::path::Path,
) {
    fields.insert(
        "session_log_warning".into(),
        serde_json::json!(devmap_serve::session_log::live_log_cap_warning(db)),
    );
}

/// Run a child `devmap build` for SessionStart auto-rebuild. Stdout is
/// discarded so the parent's status JSON stays the only line on the wire;
/// stderr keeps progress. Failure is reported in the status payload rather
/// than aborting the hook — a session that cannot rebuild must still start.
fn run_auto_rebuild(cli: &Cli) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--db").arg(cli.db());
    cmd.arg("build").arg("--repo-map").arg(cli.root_hint());
    cmd.stdout(std::process::Stdio::null());
    let output = cmd.output().map_err(|e| e.to_string())?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!(
            "auto-rebuild exited {}: {}",
            output.status.code().unwrap_or(-1),
            stderr.chars().take(500).collect::<String>()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{host_contract_fields, kernel_capabilities, render_status_text};

    #[test]
    fn render_status_text_is_compact_and_escapes_terminal_controls() {
        let mut paths = Vec::new();
        for i in 0..80 {
            paths.push(serde_json::json!({
                "path": format!("pkg/very/long/path/module_{i:03}.py"),
                "reason": "parse budget exceeded on fixture file"
            }));
        }
        let payload = serde_json::json!({
            "query_ready": false,
            "reader_ready": true,
            "schema_relation": "current",
            "schema_version": 20,
            "expected_schema_version": 20,
            "generation_id": 7,
            "node_count": 1234,
            "edge_count": 5678,
            "pending_count": 2,
            "db_path": "/tmp/repo/\x1b[31mdevmap.sqlite",
            "is_fresh": false,
            "source_freshness": {
                "fresh": false,
                "reason": "modified \x1b]0;title\x07src/a.py\nsecond line"
            },
            "rebuild_required": true,
            "rebuild_reason": "payload obsolete\x1b[31m",
            "coverage_gaps": {
                "parse_failed": { "total": 12, "shown": 12, "truncated": false, "paths": paths },
                "pattern_recovered": { "total": 4, "shown": 4, "truncated": false, "paths": [] },
                "discovery_refused": { "total": 3, "shown": 3, "truncated": false, "paths": [] }
            },
            "budget_refused": { "total": 80, "shown": 80, "truncated": false, "paths": paths },
            "quarantined_count": 5,
            "search_index_damaged": true,
            "degraded_reason": format!("bad\x1b[31m {}", "x".repeat(500)),
            "session_log_warning": "log capped\x1b[33m"
        });
        let text = render_status_text(&payload);
        assert!(
            text.len() < 2048,
            "status text must stay under 2 KiB, got {} bytes:\n{text}",
            text.len()
        );
        assert!(
            !text.contains('\x1b') && !text.contains('\x07'),
            "control characters must be escaped:\n{text}"
        );
        assert!(text.contains("status: not ready"), "{text}");
        assert!(text.contains("generation: 7"), "{text}");
        assert!(text.contains("freshness: stale"), "{text}");
        assert!(text.contains("rebuild: required"), "{text}");
        assert!(
            text.contains("parse_failed=12") && text.contains("budget_refused=80"),
            "{text}"
        );
        assert!(text.contains("quarantined: 5 path(s)"), "{text}");
        assert!(text.contains("search_index: damaged"), "{text}");
    }

    /// Every query kind a host asks through `devmap.Client.Advanced` has a
    /// capability of the same name, read from this binary's own parser. The
    /// host refuses a kind the status does not advertise, so a kind missing
    /// here is a query no host can make.
    #[test]
    fn every_host_query_kind_is_advertised() {
        let caps = kernel_capabilities();
        for kind in [
            "explore",
            "impact",
            "trace",
            "affected",
            "ask_evidence",
            "diagnostics",
            "slice_pr",
            "access",
            "writers",
            "repo_map",
            "blast",
            "suspects",
            "skeleton",
            "literals",
            "doc_drift",
            "routes",
            "api_impact",
            "cypher",
            "preview",
        ] {
            assert_eq!(
                caps[kind],
                serde_json::Value::Bool(true),
                "{kind} is not advertised: {caps}"
            );
        }
    }

    #[test]
    fn host_contract_publishes_content_bearing_and_path_keys() {
        for fields in [
            host_contract_fields(None, None, false, false),
            host_contract_fields(
                Some(devmap_store::CURRENT_SCHEMA_VERSION),
                Some(1),
                false,
                false,
            ),
        ] {
            let content_keys = fields["content_bearing_keys"]
                .as_array()
                .expect("content_bearing_keys array");
            let path_keys = fields["path_keys"].as_array().expect("path_keys array");
            assert!(
                !content_keys.is_empty(),
                "content_bearing_keys must be non-empty"
            );
            assert!(
                content_keys.iter().any(|v| v.as_str() == Some("was")),
                "content_bearing_keys missing 'was': {content_keys:?}"
            );
            for expected in ["file_path", "path", "source_file", "file"] {
                assert!(
                    path_keys.iter().any(|v| v.as_str() == Some(expected)),
                    "path_keys missing {expected:?}: {path_keys:?}"
                );
            }
        }
    }

    #[test]
    fn host_contract_publishes_snapshot_files() {
        let expected = devmap_store::snapshot_files();
        assert!(
            expected
                .iter()
                .any(|name| name == devmap_store::STORE_FILE_NAME),
            "snapshot_files missing {}: {expected:?}",
            devmap_store::STORE_FILE_NAME
        );
        assert!(
            expected
                .iter()
                .any(|name| name == devmap_store::RESOLVER_SNAPSHOT_SIDECAR_NAME),
            "snapshot_files missing {}: {expected:?}",
            devmap_store::RESOLVER_SNAPSHOT_SIDECAR_NAME
        );
        for fields in [
            host_contract_fields(None, None, false, false),
            host_contract_fields(
                Some(devmap_store::CURRENT_SCHEMA_VERSION),
                Some(1),
                false,
                false,
            ),
        ] {
            let published: Vec<&str> = fields["snapshot_files"]
                .as_array()
                .expect("snapshot_files array")
                .iter()
                .map(|v| v.as_str().expect("string snapshot_files entry"))
                .collect();
            assert_eq!(published, expected);
        }
    }
}
