//! `devmap logs`: where the durable log of the background modes lives and
//! what is in it. The copyable view for a user, an issue report or an agent:
//! it reads only, creates nothing, and works when file logging is off.

use serde_json::json;

use crate::cli::Cli;
use crate::filelog::{self, store, Platform, Policy};
use crate::output::emit_json;

/// Most lines `--tail` will print. A bound on the answer, not on the file.
const MAX_TAIL: usize = 10_000;

#[derive(clap::Args)]
#[group(id = "Logs")]
pub(crate) struct Args {
    /// Print only the log directory.
    #[arg(long, conflicts_with = "tail")]
    pub(crate) path: bool,

    /// Print the last N lines of the live log and, when it has fewer, the
    /// newest archive before it. Lines were redacted when they were written.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..=10_000))]
    pub(crate) tail: Option<u64>,

    /// Read the hook log (`devmap-hook.log`) instead of the MCP/serve log
    /// (`devmap.log`).
    #[arg(long)]
    pub(crate) hook: bool,
}

pub(crate) fn run(cli: &Cli, args: &Args) -> anyhow::Result<()> {
    let env = filelog::real_env;
    let dir = store::resolve_dir(&env, Platform::current());
    let off = (!store::enabled(&env)).then_some("disabled by DEVMAP_FILE_LOG");
    let dir = match dir {
        Ok(dir) => dir,
        Err(why) => anyhow::bail!("no log directory: {why}"),
    };
    if args.path {
        if cli.json {
            emit_json(cli, &json!({ "log_dir": dir }))?;
        } else {
            outln!("{}", dir.display());
        }
        return Ok(());
    }
    let policy = Policy::DEFAULT;
    let exists = dir.is_dir();
    let (files, capped) = if exists {
        store::list(&dir, policy.max_entries)?
    } else {
        (Vec::new(), false)
    };
    let stem = if args.hook {
        store::STEM_HOOK
    } else {
        store::STEM_SERVING
    };
    let tail = match args.tail {
        Some(count) if exists => Some(store::tail(&dir, stem, (count as usize).min(MAX_TAIL))?),
        Some(_) => Some(Vec::new()),
        None => None,
    };
    if cli.json {
        let rows: Vec<_> = files
            .iter()
            .map(|file| {
                json!({
                    "name": file.name,
                    "path": file.path,
                    "stem": file.stem,
                    "kind": match file.kind {
                        store::Kind::Live => "live",
                        store::Kind::Archive => "archive",
                    },
                    "size_bytes": file.size,
                    "modified": filelog::iso_seconds(file.modified),
                })
            })
            .collect();
        let mut payload = json!({
            "log_dir": dir,
            "log_dir_exists": exists,
            "file_log": {
                "enabled": off.is_none(),
                "reason": off,
            },
            "retention": {
                "days": Policy::RETAIN_DAYS,
                "rotate_bytes": policy.rotate_bytes,
                "dir_cap_bytes": policy.dir_cap_bytes,
            },
            "files": rows,
            "files_capped": capped,
        });
        if let Some(lines) = &tail {
            payload["tail"] = json!({ "stem": stem, "lines": lines });
        }
        emit_json(cli, &payload)?;
        return Ok(());
    }
    if let Some(lines) = &tail {
        for line in lines {
            outln!("{line}");
        }
        return Ok(());
    }
    outln!("log_dir    {}", dir.display());
    match &off {
        Some(why) => outln!("file_log   off ({why})"),
        None => outln!("file_log   on (turn off with DEVMAP_FILE_LOG=0)"),
    }
    outln!(
        "retention  {} days; rotates past {} MiB or at a UTC day change; directory cap {} MiB",
        Policy::RETAIN_DAYS,
        policy.rotate_bytes / (1024 * 1024),
        policy.dir_cap_bytes / (1024 * 1024)
    );
    if !exists {
        outln!("files      none yet (the directory does not exist)");
    }
    for file in &files {
        outln!(
            "  {:<44} {:>10} B  {}  {}",
            file.name,
            file.size,
            filelog::iso_seconds(file.modified),
            match file.kind {
                store::Kind::Live => "live",
                store::Kind::Archive => "archive",
            }
        );
    }
    if capped {
        outln!("  (listing stopped at {} entries)", policy.max_entries);
    }
    Ok(())
}
