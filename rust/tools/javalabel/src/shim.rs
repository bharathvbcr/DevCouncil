//! Invokes the JDK `javac` semantic shim (`shim/JavaLabelShim.java`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::run::{build_labels, Outcome, Record, ShimOutput};

#[derive(Debug, Clone)]
pub struct JavaConfig {
    pub javac: PathBuf,
    pub java: PathBuf,
    pub shim: PathBuf,
    pub classpath: Option<String>,
    pub max_sites: usize,
    pub overall_budget: Duration,
    pub trace: bool,
}

impl Default for JavaConfig {
    fn default() -> Self {
        let shim = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("shim/JavaLabelShim.java");
        Self {
            javac: PathBuf::from("javac"),
            java: PathBuf::from("java"),
            shim,
            classpath: None,
            max_sites: 2_000_000,
            overall_budget: Duration::from_secs(2 * 60 * 60),
            trace: false,
        }
    }
}

/// Verify that `javac`, `java`, and the shim source file are available.
pub fn check_prerequisites(config: &JavaConfig) -> Result<String, String> {
    if !config.shim.is_file() {
        return Err(format!("javac shim not found at {}", config.shim.display()));
    }
    let out = Command::new(&config.javac)
        .arg("-version")
        .output()
        .map_err(|e| format!("failed to run {}: {e}", config.javac.display()))?;
    if !out.status.success() {
        return Err(format!(
            "{} -version exited with {}",
            config.javac.display(),
            out.status
        ));
    }
    let ver = String::from_utf8_lossy(&out.stdout);
    let ver = if ver.trim().is_empty() {
        String::from_utf8_lossy(&out.stderr).into_owned()
    } else {
        ver.into_owned()
    };
    let java_out = Command::new(&config.java)
        .arg("-version")
        .output()
        .map_err(|e| format!("failed to run {}: {e}", config.java.display()))?;
    if !java_out.status.success() {
        return Err(format!(
            "{} -version exited with {}",
            config.java.display(),
            java_out.status
        ));
    }
    Ok(ver.lines().next().unwrap_or("javac").trim().to_string())
}

/// Label every Java file in `root` using JDK `javac` semantic resolution.
pub fn label_checkout(root: &Path, config: &JavaConfig) -> Result<Outcome, String> {
    let _javac_ver = check_prerequisites(config)?;
    let canon_root = std::fs::canonicalize(root).map_err(|e| format!("{}: {e}", root.display()))?;

    let (discovered, _) = devmap_extract::collect_sources_with_report(&canon_root)
        .map_err(|e| format!("discover sources in {}: {e}", canon_root.display()))?;
    let mut sources: Vec<(String, String)> = Vec::new();
    for (rel, src) in discovered {
        if devmap_extract::detect_language(Path::new(&rel)) != "java" {
            continue;
        }
        sources.push((rel, src));
    }
    sources.sort_by(|a, b| a.0.cmp(&b.0));

    let temp_dir = std::env::temp_dir().join(format!(
        "devmap-javalabel-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&temp_dir)
        .map_err(|e| format!("create temp dir {}: {e}", temp_dir.display()))?;

    let result = run_shim(&canon_root, &sources, config, &temp_dir);
    let _ = std::fs::remove_dir_all(&temp_dir);
    let shim_out = result?;
    Ok(build_labels(
        &sources,
        &shim_out,
        config.max_sites,
        config.trace,
    ))
}

fn run_shim(
    root: &Path,
    sources: &[(String, String)],
    config: &JavaConfig,
    temp_dir: &Path,
) -> Result<ShimOutput, String> {
    let classes_dir = temp_dir.join("classes");
    std::fs::create_dir_all(&classes_dir).map_err(|e| format!("create classes dir: {e}"))?;

    // Compile JavaLabelShim.java into temp_dir/classes.
    let compile = Command::new(&config.javac)
        .arg("-d")
        .arg(&classes_dir)
        .arg(&config.shim)
        .output()
        .map_err(|e| format!("failed to compile javac shim: {e}"))?;
    if !compile.status.success() {
        return Err(format!(
            "failed to compile {}: {}",
            config.shim.display(),
            String::from_utf8_lossy(&compile.stderr)
        ));
    }

    let files_list = temp_dir.join("files.txt");
    let list_body: String = sources.iter().map(|(rel, _)| format!("{rel}\n")).collect();
    std::fs::write(&files_list, list_body).map_err(|e| format!("write files list: {e}"))?;

    let mut cmd = Command::new(&config.java);
    cmd.arg("-cp")
        .arg(&classes_dir)
        .arg("JavaLabelShim")
        .arg(root)
        .arg(&files_list);
    if let Some(cp) = &config.classpath {
        cmd.arg(cp);
    }

    let out = cmd
        .output()
        .map_err(|e| format!("failed to run JavaLabelShim: {e}"))?;

    let mut parsed = ShimOutput::default();
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Record>(trimmed) {
            Ok(Record::Start(s)) => parsed.start = Some(s),
            Ok(Record::File(f)) => {
                parsed.files.insert(f.file.clone(), f);
            }
            Ok(Record::Done(d)) => parsed.done = Some(d),
            Err(e) => {
                parsed.failure = Some(format!("malformed shim line: {e}"));
                break;
            }
        }
    }
    if !out.status.success() && parsed.failure.is_none() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        parsed.failure = Some(format!(
            "shim exited with {}: {}",
            out.status,
            stderr.trim()
        ));
    }
    Ok(parsed)
}
