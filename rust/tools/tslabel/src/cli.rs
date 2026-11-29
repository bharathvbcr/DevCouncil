//! The command line: rustlabel's output flags (`-root`, `-dead`, `-o`,
//! `-report`, `-trace`) and the bounds and locations this oracle adds. Both
//! `-flag` and `--flag` are accepted.

use std::path::PathBuf;
use std::time::Duration;

use crate::shim::ShimConfig;

pub const USAGE: &str = "usage: tslabel -root <checkout> [-dead <dead.json>] [-o <labels.json>] [-report <report.json>] [-trace <trace.txt>]\n               [-max-sites N] [-deadline-secs S] [-node <node>] [-shim <tslabel-shim.mjs>] [-modules <node_modules>]";

#[derive(Debug)]
pub struct Options {
    pub root: PathBuf,
    pub dead: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub report: Option<PathBuf>,
    /// Where to write the per-site trace; setting it turns tracing on.
    pub trace: Option<PathBuf>,
    pub config: ShimConfig,
}

fn number(flag: &str, value: Option<&String>) -> Result<u64, String> {
    let value = value.ok_or_else(|| format!("{flag} needs a value"))?;
    match value.parse::<u64>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err(format!("{flag} wants a positive integer, got {value:?}")),
    }
}

/// Parse `args` (without the program name). `Err` is a usage error.
pub fn parse(args: &[String]) -> Result<Options, String> {
    let mut config = ShimConfig::default();
    let (mut root, mut dead, mut out, mut report, mut trace) = (None, None, None, None, None);
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let flag = arg.trim_start_matches('-');
        if flag.len() == arg.len() || arg.starts_with("---") {
            return Err(format!("unexpected argument {arg:?}"));
        }
        let mut path = |what: &str| {
            it.next()
                .map(PathBuf::from)
                .ok_or_else(|| format!("{what} needs a value"))
        };
        match flag {
            "root" => root = Some(path(arg)?),
            "dead" => dead = Some(path(arg)?),
            "o" => out = Some(path(arg)?),
            "report" => report = Some(path(arg)?),
            "trace" => trace = Some(path(arg)?),
            "node" => config.node = path(arg)?,
            "shim" => config.script = path(arg)?,
            "modules" => config.node_modules = Some(path(arg)?),
            "max-sites" => config.max_sites = number(arg, it.next())? as usize,
            "deadline-secs" => config.overall_budget = Duration::from_secs(number(arg, it.next())?),
            _ => return Err(format!("unknown flag {arg:?}")),
        }
    }
    let root = root.ok_or("-root is required")?;
    config.trace = trace.is_some();
    Ok(Options {
        root,
        dead,
        out,
        report,
        trace,
        config,
    })
}
