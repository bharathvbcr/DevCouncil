use crate::cli::Cli;
use crate::output::{emit_json, open_for_read};

#[derive(clap::Args)]
#[group(id = "History")]
pub(crate) struct Args {
    #[arg(short, long, default_value_t = 10)]
    pub(crate) last: usize,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let Args { last } = args;
    let store = open_for_read(cli)?.require_plain()?;
    let rows = store.build_history(*last)?;

    let opt_delta = |curr: Option<u64>, prev: Option<u64>| -> Option<i64> {
        match (curr, prev) {
            (Some(c), Some(p)) => Some(c as i64 - p as i64),
            _ => None,
        }
    };

    if cli.json {
        // Deltas are reported against the next-older row, so the oldest
        // row in the window carries none rather than a fabricated zero.
        let entries: Vec<serde_json::Value> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| {
                let previous = rows.get(index + 1);
                serde_json::json!({
                    "generation_id": row.generation_id,
                    "built_at": row.built_at,
                    "head_sha": row.head_sha,
                    "files": row.files,
                    "symbols": row.symbols,
                    "edges": row.edges,
                    "dead_confident": row.dead_confident,
                    "dead_ambiguous": row.dead_ambiguous,
                    "parse_failed": row.parse_failed,
                    "languages_covered": row.languages_covered,
                    "build_ms": row.build_ms,
                    "db_bytes": row.db_bytes,
                    "subsystem_cycles": row.subsystem_cycles,
                    "boundary_violations": row.boundary_violations,
                    "cross_subsystem_edges": row.cross_subsystem_edges,
                    "delta": previous.map(|prev| serde_json::json!({
                        "symbols": row.symbols as i64 - prev.symbols as i64,
                        "edges": row.edges as i64 - prev.edges as i64,
                        "dead_confident": row.dead_confident as i64 - prev.dead_confident as i64,
                        "subsystem_cycles": opt_delta(row.subsystem_cycles, prev.subsystem_cycles),
                        "boundary_violations": opt_delta(row.boundary_violations, prev.boundary_violations),
                        "cross_subsystem_edges": opt_delta(row.cross_subsystem_edges, prev.cross_subsystem_edges),
                        "build_ms": match (row.build_ms, prev.build_ms) {
                            (Some(current), Some(previous)) => Some(current as i128 - previous as i128),
                            _ => None,
                        },
                    })),
                })
            })
            .collect();
        emit_json(
            cli,
            &serde_json::json!({ "shown": rows.len(), "history": entries }),
        )?;
    } else if rows.is_empty() {
        outln!("No build history yet — run `devmap build` first.");
    } else {
        outln!(
            "{:>5}  {:<12} {:>7} {:>8} {:>8} {:>6} {:>6} {:>5} {:>7} {:>9} {:>8}",
            "gen",
            "head",
            "files",
            "symbols",
            "edges",
            "dead",
            "cycles",
            "viol",
            "x_edge",
            "build_ms",
            "db_MiB"
        );
        let fmt_opt = |v: Option<u64>| v.map_or_else(|| "-".to_string(), |n| n.to_string());
        for (index, row) in rows.iter().enumerate() {
            let head: String = row.head_sha.chars().take(12).collect();
            let delta = rows
                .get(index + 1)
                .map(|prev| {
                    let mut parts = vec![
                        format!("{:+} sym", row.symbols as i64 - prev.symbols as i64),
                        format!("{:+} edge", row.edges as i64 - prev.edges as i64),
                        format!(
                            "{:+} dead",
                            row.dead_confident as i64 - prev.dead_confident as i64
                        ),
                    ];
                    if let Some(dc) = opt_delta(row.subsystem_cycles, prev.subsystem_cycles) {
                        parts.push(format!("{dc:+} cyc"));
                    }
                    if let Some(dv) = opt_delta(row.boundary_violations, prev.boundary_violations) {
                        parts.push(format!("{dv:+} viol"));
                    }
                    if let Some(dx) =
                        opt_delta(row.cross_subsystem_edges, prev.cross_subsystem_edges)
                    {
                        parts.push(format!("{dx:+} x_edge"));
                    }
                    format!("  ({})", parts.join(", "))
                })
                .unwrap_or_default();
            outln!(
                "{:>5}  {:<12} {:>7} {:>8} {:>8} {:>6} {:>6} {:>5} {:>7} {:>9} {:>8.2}{}",
                row.generation_id,
                head,
                row.files,
                row.symbols,
                row.edges,
                row.dead_confident,
                fmt_opt(row.subsystem_cycles),
                fmt_opt(row.boundary_violations),
                fmt_opt(row.cross_subsystem_edges),
                row.build_ms
                    .map_or_else(|| "-".to_string(), |value| value.to_string()),
                row.db_bytes as f64 / (1024.0 * 1024.0),
                delta
            );
        }
    }
    Ok(())
}
