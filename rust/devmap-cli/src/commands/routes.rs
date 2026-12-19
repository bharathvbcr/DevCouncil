use std::path::PathBuf;

use devmap_store::Store;

use crate::cli::{default_root_hint, root_parser, Cli};
use crate::output::{emit_text_footer, open_for_read, ReadStore, TextFooter};

#[derive(clap::Args)]
#[group(id = "Routes")]
pub(crate) struct Args {
    #[arg(default_value_os_t = default_root_hint(), value_parser = root_parser())]
    pub(crate) path: PathBuf,
    /// Only routes matching this path or id.
    #[arg(long)]
    pub(crate) filter: Option<String>,
    /// Files the client scan may open before it stops.
    #[arg(long, default_value_t = 5_000)]
    pub(crate) max_files: usize,
    /// Largest file the client scan will read, in bytes.
    #[arg(long, default_value_t = 1 << 20)]
    pub(crate) max_file_bytes: u64,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args {
        path,
        filter,
        max_files,
        max_file_bytes,
    } = args;
    let read_store = open_for_read(cli)?;
    let budget = scan_budget(*max_files, *max_file_bytes);
    let root = read_store.repo_root(path)?;
    let mapped = match &read_store {
        ReadStore::Plain(store) => devmap_query::api_routes::route_map_from_store(
            &root,
            store,
            &budget,
            filter.as_deref(),
        )?,
        ReadStore::Stacked(stacked) => {
            let graph = devmap_query::graph_core_for_stacked(stacked)?;
            let mut mapped = devmap_query::api_routes::route_map(&root, &graph, &budget);
            if let Some(filter) = filter {
                devmap_query::api_routes::retain_matching_routes(&mut mapped, filter);
            }
            stamp_stacked_freshness(&mut mapped, stacked);
            mapped
        }
    };
    if cli.json {
        read_store.emit_answer(cli, mapped)?;
    } else {
        report_routes(&mapped);
        emit_text_footer(
            &TextFooter::freshness_and_lane(None, Some(&read_store)),
            cli.verbose,
        )?;
    }
    Ok(())
}

/// The client scan's bounds, from the flags.
pub(crate) fn scan_budget(
    max_files: usize,
    max_file_bytes: u64,
) -> devmap_query::api_routes::ScanBudget {
    devmap_query::api_routes::ScanBudget {
        max_files,
        max_file_bytes,
        ..Default::default()
    }
}

/// The tree the scan reads, which is the one the store was built from.
///
/// The path argument names a repository; the store records the root it indexed.
/// Those disagree when `--db` points elsewhere, and the file paths in the graph
/// are relative to the *store's* root — resolving them against the argument
/// would read a different tree, or nothing.
pub(crate) fn repo_root_for(store: &Store, path: &std::path::Path) -> anyhow::Result<PathBuf> {
    Ok(store
        .latest_repo_root()?
        .map(PathBuf::from)
        .unwrap_or_else(|| path.to_path_buf()))
}

/// One line per route, then the scan's own limits.
fn report_routes(mapped: &serde_json::Value) {
    let routes = mapped["routes"].as_array().cloned().unwrap_or_default();
    if routes.is_empty() {
        outln!("No routes in this generation.");
    }
    for route in &routes {
        let handlers: Vec<String> = route["handlers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|h| match h["resolution"].as_str() {
                Some("ambiguous") => format!(
                    "{} (ambiguous: {} candidates)",
                    h["id"].as_str().unwrap_or("?"),
                    h["candidates"].as_array().map(Vec::len).unwrap_or(0)
                ),
                Some("unresolved") => format!("{} (unresolved)", h["id"].as_str().unwrap_or("?")),
                _ => h["id"].as_str().unwrap_or("?").to_string(),
            })
            .collect();
        outln!(
            "{:<7} {}  -> {}",
            route["verb"].as_str().unwrap_or("ANY"),
            route["path"].as_str().unwrap_or(""),
            if handlers.is_empty() {
                "(no handler)".to_string()
            } else {
                handlers.join(", ")
            }
        );
        let consumers = route["consumers"].as_array().map(Vec::len).unwrap_or(0);
        if consumers > 0 {
            outln!("        {consumers} client call site(s)");
        }
    }
    report_scan(mapped);
}

/// Replace the graph-only `Unverified` freshness stamp with the stacked
/// worktree's freshness verdict on `ReadStore::Stacked` route responses.
pub(crate) fn stamp_stacked_freshness(
    payload: &mut serde_json::Value,
    stacked: &devmap_query::StackedStore,
) {
    if let Some(map) = payload.as_object_mut() {
        if let Ok(freshness) = serde_json::to_value(stacked.delta_source_freshness()) {
            map.insert("source_freshness".to_string(), freshness);
        }
    }
}

/// Format the human-readable scan-incompleteness line for `routes`,
/// `api-impact`, and `shape-check`, or `None` when the scan completed cleanly.
pub(crate) fn format_scan_line(payload: &serde_json::Value) -> Option<String> {
    let scan = &payload["scan"];
    match scan["complete"].as_bool() {
        Some(true) => return None,
        Some(false) => {}
        // Absent is not complete. The library reads this same field as
        // `unwrap_or(false)`; defaulting the *human* output to "complete" is
        // how an answer that never reported its coverage comes to read as one
        // that covered everything.
        None => {
            return Some(
                "  scan coverage not reported; the counts above are not a completeness claim."
                    .to_string(),
            );
        }
    }
    let mut extras: Vec<String> = Vec::new();
    let unreadable_shape = scan["sites_unreadable_shape"].as_u64().unwrap_or(0);
    if unreadable_shape > 0 {
        extras.push(format!("{unreadable_shape} unreadable-shape call site(s)"));
    }
    let dropped_sites = scan["sites_dropped_budget"].as_u64().unwrap_or(0);
    if dropped_sites > 0 {
        extras.push(format!("{dropped_sites} call site(s) dropped for budget"));
    }
    let handler_unavail = scan["handler_sources_unavailable"].as_u64().unwrap_or(0);
    if handler_unavail > 0 {
        extras.push(format!("{handler_unavail} handler source(s) unavailable"));
    }
    if scan["cancelled"].as_bool() == Some(true) {
        extras.push("cancelled".to_string());
    }
    let suffix = if extras.is_empty() {
        String::new()
    } else {
        format!("; {}", extras.join(", "))
    };
    Some(format!(
        "  scan incomplete: read {} of {} file(s); {} skipped for budget, \
{} over size, {} unreadable{suffix}. Counts above are lower bounds.",
        scan["files_read"].as_u64().unwrap_or(0),
        scan["files_eligible"].as_u64().unwrap_or(0),
        scan["files_skipped_budget"].as_u64().unwrap_or(0),
        scan["files_over_size"].as_u64().unwrap_or(0),
        scan["files_unreadable"].as_u64().unwrap_or(0),
    ))
}

/// What the scan read, and what it did not. Printed whenever it did not finish,
/// because every count above it is then a lower bound.
pub(crate) fn report_scan(payload: &serde_json::Value) {
    if let Some(line) = format_scan_line(payload) {
        outln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::format_scan_line;
    use serde_json::json;

    #[test]
    fn report_scan_prints_sites_unreadable_shape_when_nonzero() {
        let payload = json!({
            "scan": {
                "complete": false,
                "files_read": 10,
                "files_eligible": 10,
                "files_skipped_budget": 0,
                "files_over_size": 0,
                "files_unreadable": 0,
                "sites_unreadable_shape": 4,
                "sites_dropped_budget": 0,
                "handler_sources_unavailable": 0,
                "cancelled": false
            }
        });
        let line = format_scan_line(&payload).expect("incomplete scan must emit a line");
        assert!(
            line.contains("4 unreadable-shape call site(s)"),
            "expected sites_unreadable_shape in report_scan line, got: {line}"
        );
    }

    #[test]
    fn report_scan_omits_line_when_complete() {
        let payload = json!({
            "scan": {
                "complete": true,
                "files_read": 5,
                "files_eligible": 5,
                "files_skipped_budget": 0,
                "files_over_size": 0,
                "files_unreadable": 0,
                "sites_unreadable_shape": 0
            }
        });
        assert!(format_scan_line(&payload).is_none());
    }
}
