//! Running a real language server via `devmap_resolve::lsp::LspSession`.

use std::path::Path;
use std::time::{Duration, Instant};

use devmap_extract::languages::detect_language;
use devmap_resolve::lsp::{
    find_server_binary, LspAnswer, LspDidNotRun, LspQuery, LspSession, LspSessionOptions,
};
use rustlabel::run::{LocateFailure, Locator};

use crate::registry::{find_oracle_server, OracleServerSpec};
use crate::run::{label_language, OracleLimits, OracleOutcome};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub request_budget: Duration,
    pub load_budget: Duration,
    pub overall_budget: Duration,
    pub max_sites: usize,
    pub label_dead: bool,
    pub trace: bool,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            request_budget: Duration::from_secs(30),
            load_budget: Duration::from_secs(300),
            overall_budget: Duration::from_secs(3600),
            max_sites: 500_000,
            label_dead: true,
            trace: false,
        }
    }
}

struct SessionLocator {
    session: LspSession,
}

impl Locator for SessionLocator {
    fn locate(
        &mut self,
        query: LspQuery,
        file: &str,
        source: &str,
        line: u32,
        character: u32,
    ) -> Result<LspAnswer, LocateFailure> {
        let mut last = String::new();
        for attempt in 0..3 {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(200));
            }
            match self.session.query(query, file, source, line, character) {
                Ok(answer) => return Ok(answer),
                Err(error) if self.session.is_usable() => last = format!("{error:?}"),
                Err(error) => return Err(LocateFailure::Fatal(format!("{error:?}"))),
            }
        }
        Err(LocateFailure::Request(last))
    }
}

/// Label all files of `language` in `root` using the pinned language server.
pub fn label_checkout(
    root: &Path,
    language: &str,
    config: &ServerConfig,
) -> Result<OracleOutcome, String> {
    let spec: &'static OracleServerSpec = find_oracle_server(language).ok_or_else(|| {
        format!("unsupported oracle language {language:?}; run with -list-servers to see supported languages")
    })?;
    let root = root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let path_env = std::env::var_os("PATH");
    let binary =
        find_server_binary(spec.binary, path_env.as_deref(), &root).map_err(|e| match e {
            LspDidNotRun::MissingBinary => {
                format!(
                    "{} (pinned v{}) for {} is not on PATH",
                    spec.binary, spec.pinned_version, spec.language
                )
            }
            other => format!("{} was refused: {other:?}", spec.binary),
        })?;

    let (sources, _) = devmap_extract::collect_sources_with_report(&root)
        .map_err(|e| format!("reading {}: {e}", root.display()))?;
    let files: Vec<(String, String)> = sources
        .into_iter()
        .filter(|(rel, _)| detect_language(Path::new(rel)) == spec.language)
        .collect();
    if files.is_empty() {
        return Err(format!(
            "no {} files found under {}",
            spec.language,
            root.display()
        ));
    }

    let deadline = Instant::now() + config.overall_budget;
    let lsp_spec = spec.as_lsp_server_spec();
    let options = LspSessionOptions {
        request_budget: config.request_budget,
        ..LspSessionOptions::default()
    };
    let session = LspSession::start(&lsp_spec, &binary, &root, deadline, &options)
        .map_err(|e| format!("starting {} for {}: {e:?}", spec.binary, spec.language))?;
    let server_version = session.server_version().map(str::to_string);
    let mut locator = SessionLocator { session };
    let limits = OracleLimits {
        max_sites: config.max_sites,
        deadline,
        label_dead: config.label_dead,
        trace: config.trace,
    };
    let mut outcome = label_language(
        spec.language,
        spec.lsp_id,
        spec.pinned_version,
        &files,
        &mut locator,
        &limits,
    );
    outcome.report.server = server_version;
    locator.session.shutdown();
    Ok(outcome)
}
