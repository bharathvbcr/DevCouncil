//! Running the node shim for a checkout: what it needs installed, the request
//! it is given, and the bounds it runs under.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use devmap_extract::subprocess::{self, Bounds};
use rustlabel::namer::Namer;

use crate::run::{is_typescript_family, label, Outcome, ShimOutput};

/// How the shim is run and how long a run may take.
#[derive(Debug, Clone)]
pub struct ShimConfig {
    /// The node binary; `node` on PATH by default.
    pub node: PathBuf,
    /// `tslabel-shim.mjs`.
    pub script: PathBuf,
    /// The `node_modules` holding the pinned `typescript`. `None` is the one
    /// beside the script (`npm ci` in `shim/`).
    pub node_modules: Option<PathBuf>,
    /// The whole run. The shim stops starting files at the deadline and says
    /// which it did not label; the process is killed a minute after it.
    pub overall_budget: Duration,
    /// Most sites the shim binds; sites past it are counted as skipped and
    /// their callers are not covered.
    pub max_sites: usize,
    /// Most bytes of shim output read.
    pub output_cap: usize,
    /// Keep one line per site saying what became of it.
    pub trace: bool,
}

impl Default for ShimConfig {
    fn default() -> Self {
        Self {
            node: PathBuf::from("node"),
            script: default_script(),
            node_modules: std::env::var_os("TSLABEL_NODE_MODULES").map(PathBuf::from),
            overall_budget: Duration::from_secs(2 * 3600),
            max_sites: 5_000_000,
            output_cap: 2 << 30,
            trace: false,
        }
    }
}

impl ShimConfig {
    /// A fixture-sized run: short bounds, so a hung shim fails the test.
    pub fn for_tests() -> Self {
        Self {
            overall_budget: Duration::from_secs(300),
            max_sites: 100_000,
            ..Self::default()
        }
    }

    fn modules(&self) -> PathBuf {
        self.node_modules.clone().unwrap_or_else(|| {
            self.script
                .parent()
                .unwrap_or(Path::new("."))
                .join("node_modules")
        })
    }
}

/// The shim committed beside this crate.
pub fn default_script() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("shim/tslabel-shim.mjs")
}

/// What a run needs installed: node 18 or newer, the shim, and the pinned
/// `typescript` package. The shim itself refuses a `typescript` whose version
/// is not the one `shim/package.json` pins.
pub fn check_prerequisites(config: &ShimConfig) -> Result<(), String> {
    if !config.script.is_file() {
        return Err(format!("the shim is missing: {}", config.script.display()));
    }
    let modules = config.modules();
    if !modules.join("typescript/package.json").is_file() {
        return Err(format!(
            "the pinned typescript package is not installed in {}; run `npm ci --prefix {}` (or point -modules / TSLABEL_NODE_MODULES at a node_modules holding it)",
            modules.display(),
            config.script.parent().unwrap_or(Path::new(".")).display()
        ));
    }
    let mut node = subprocess::session_command(&config.node);
    node.arg("--version");
    let done = subprocess::run_bounded(
        &mut node,
        Bounds {
            deadline: Duration::from_secs(30),
            stdout_cap: 4096,
            stderr_cap: 4096,
        },
    )
    .map_err(|e| format!("{}: {e}", config.node.display()))?;
    let version = done.stdout_lossy();
    let major: u32 = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()
        .and_then(|m| m.parse().ok())
        .unwrap_or(0);
    if !done.status.success() || major < 18 {
        return Err(format!(
            "node 18 or newer is required; {} reports {:?}",
            config.node.display(),
            version.trim()
        ));
    }
    Ok(())
}

/// Label every TypeScript-family file DevMap would index under `root`.
///
/// Fails, rather than returning partial labels, when the shim cannot start or
/// stops before it reports anything (a tsconfig it cannot read, a missing
/// compiler). A shim that stops partway still returns: what it reported is
/// real, and the report says how many files went unreported.
pub fn label_checkout(root: &Path, config: &ShimConfig) -> Result<Outcome, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let (sources, _) = devmap_extract::collect_sources_with_report(&root)
        .map_err(|e| format!("reading {}: {e}", root.display()))?;
    let files: Vec<(String, String)> = sources
        .into_iter()
        .filter(|(path, _)| is_typescript_family(path))
        .collect();
    if files.is_empty() {
        return Err(format!(
            "{} holds no TypeScript or JavaScript source DevMap indexes",
            root.display()
        ));
    }
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_millis();
    let request = serde_json::json!({
        "root": root,
        "files": files.iter().map(|(p, _)| p).collect::<Vec<_>>(),
        "deadline_ms": now_ms + config.overall_budget.as_millis(),
        "max_sites": config.max_sites,
    });
    // The request goes in a file of its own outside the checkout: the bounded
    // runner gives the child no stdin. Runs in one process (parallel tests)
    // each get their own file; the millisecond alone collides.
    static RUNS: AtomicU64 = AtomicU64::new(0);
    let request_path = std::env::temp_dir().join(format!(
        "tslabel-request-{}-{now_ms}-{}.json",
        std::process::id(),
        RUNS.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&request_path, request.to_string())
        .map_err(|e| format!("{}: {e}", request_path.display()))?;
    let mut node = subprocess::session_command(&config.node);
    node.arg(&config.script)
        .arg(&request_path)
        .env("TSLABEL_NODE_MODULES", config.modules())
        .current_dir(&root);
    let ran = subprocess::run_bounded(
        &mut node,
        Bounds {
            deadline: config.overall_budget + Duration::from_secs(60),
            stdout_cap: config.output_cap,
            stderr_cap: 64 * 1024,
        },
    );
    let _ = std::fs::remove_file(&request_path);
    let done = ran.map_err(|e| format!("the tslabel shim did not finish: {e}"))?;
    if done.stdout_truncated {
        return Err(format!(
            "the shim wrote more than {} bytes; raise the output cap",
            config.output_cap
        ));
    }
    let stdout = String::from_utf8(done.stdout.clone())
        .map_err(|e| format!("the shim's output is not UTF-8: {e}"))?;
    let mut shim = ShimOutput::parse(&stdout)?;
    if !done.status.success() {
        let why = format!("{}: {}", done.status, done.stderr_trimmed());
        if shim.start.is_none() {
            return Err(format!("the tslabel shim refused the checkout ({why})"));
        }
        shim.failure = Some(why);
    } else if shim.done.is_none() {
        shim.failure = Some("the shim exited without its closing record".to_string());
    }
    let namer = Namer::new(&files);
    Ok(label(&files, &namer, &shim, config.trace))
}
