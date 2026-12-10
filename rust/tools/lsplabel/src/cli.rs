//! Command-line parsing for `lsplabel`.

use std::path::PathBuf;
use std::time::Duration;

use crate::server::ServerConfig;

pub const USAGE: &str = "\
usage:
  lsplabel -list-servers
  lsplabel -root <checkout> -lang <language> [-o <labels.json>] [-report <report.json>]
           [-trace <trace.txt>] [-no-dead] [-max-sites N] [-deadline-secs N] [-request-secs N]";

#[derive(Debug, Clone)]
pub enum Command {
    ListServers,
    Run(Options),
}

#[derive(Debug, Clone)]
pub struct Options {
    pub root: PathBuf,
    pub language: String,
    pub out: Option<PathBuf>,
    pub report: Option<PathBuf>,
    pub trace: Option<PathBuf>,
    pub config: ServerConfig,
}

pub fn parse(args: &[String]) -> Result<Command, String> {
    if args
        .iter()
        .any(|a| a == "-list-servers" || a == "--list-servers")
    {
        return Ok(Command::ListServers);
    }
    let mut root: Option<PathBuf> = None;
    let mut language: Option<String> = None;
    let mut out: Option<PathBuf> = None;
    let mut report: Option<PathBuf> = None;
    let mut trace: Option<PathBuf> = None;
    let mut config = ServerConfig::default();

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next = |i: &mut usize, name: &str| -> Result<String, String> {
            *i += 1;
            args.get(*i)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "-root" | "--root" => root = Some(PathBuf::from(next(&mut i, flag)?)),
            "-lang" | "--lang" => language = Some(next(&mut i, flag)?),
            "-o" | "--out" => out = Some(PathBuf::from(next(&mut i, flag)?)),
            "-report" | "--report" => report = Some(PathBuf::from(next(&mut i, flag)?)),
            "-trace" | "--trace" => {
                trace = Some(PathBuf::from(next(&mut i, flag)?));
                config.trace = true;
            }
            "-no-dead" | "--no-dead" => config.label_dead = false,
            "-max-sites" | "--max-sites" => {
                let raw = next(&mut i, flag)?;
                config.max_sites = raw.parse().map_err(|e| format!("{flag} {raw:?}: {e}"))?;
            }
            "-deadline-secs" | "--deadline-secs" => {
                let raw = next(&mut i, flag)?;
                let secs: u64 = raw.parse().map_err(|e| format!("{flag} {raw:?}: {e}"))?;
                config.overall_budget = Duration::from_secs(secs);
            }
            "-request-secs" | "--request-secs" => {
                let raw = next(&mut i, flag)?;
                let secs: u64 = raw.parse().map_err(|e| format!("{flag} {raw:?}: {e}"))?;
                config.request_budget = Duration::from_secs(secs);
            }
            other => return Err(format!("unknown flag {other:?}")),
        }
        i += 1;
    }

    Ok(Command::Run(Options {
        root: root.ok_or_else(|| "missing -root".to_string())?,
        language: language.ok_or_else(|| "missing -lang".to_string())?,
        out,
        report,
        trace,
        config,
    }))
}
