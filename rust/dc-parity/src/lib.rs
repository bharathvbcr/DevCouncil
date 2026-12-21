//! Unified cross-repository schema parity verifier.
//!
//! Imports DevCouncil's schema constants directly at compile time and compares
//! them against `protocols/schema-versions/v1.json`, vendored crates, git pins,
//! and installed binaries (`devmap`, `dcstore`, `dcverify`, `dcgrep`,
//! `waylode-mcp`).

pub mod owner;
pub mod probes;
pub mod rust_scan;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::Serialize;

use crate::owner::{OwnerSchemas, verify_manifest};
use crate::probes::{
    dcgrep_row, dcstore_row, dcverify_row, devmap_row, judge_pairs, mcp_server_row, probe_devmap,
    resolve_on_path,
};
use crate::rust_scan::{extract_rust_constant, extract_rust_constant_with_visibility};

pub const DEFAULT_TIMEOUT_MS: u64 = 10_000;
pub const DEFAULT_APP_PATH: &str = "/Applications/Waylode.app";
const SERVER_BIN: &str = "waylode-mcp";
const LEGACY_SERVER_BIN: &str = "gitpulse-mcp";

/// Per-row parity verdict. Only `Match` and `Absent` pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Match,
    Stale,
    Unverifiable,
    Absent,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Match => "match",
            Self::Stale => "stale",
            Self::Unverifiable => "unverifiable",
            Self::Absent => "absent",
        }
    }
}

/// One row of the parity report table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Row {
    pub reader: String,
    pub verdict: Verdict,
    pub detail: String,
}

/// Structured output emitted by `dc-parity --json`.
#[derive(Debug, Clone, Serialize)]
pub struct ParityReport {
    pub ok: bool,
    pub owner: OwnerSchemas,
    pub devcouncil: Option<String>,
    pub rows: Vec<Row>,
    pub summary: String,
}

/// Structured output emitted by `dc-parity --vendor-check --json`.
#[derive(Debug, Clone, Serialize)]
pub struct VendorCheckReport {
    pub ok: bool,
    pub vendored: i64,
    pub vendored_schemas: VendorSchemas,
    pub cli: VendorCliInfo,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorSchemas {
    pub store: i64,
    pub extract: i64,
    pub lease: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VendorCliInfo {
    pub available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extract: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Execution options for `dc-parity`.
#[derive(Debug, Clone)]
pub struct Options {
    pub devcouncil: Option<PathBuf>,
    pub waylode: Option<PathBuf>,
    pub manvi: Option<PathBuf>,
    pub jarvis: Option<PathBuf>,
    pub app: PathBuf,
    pub timeout: Duration,
    pub devmap_bin: Option<PathBuf>,
    pub dcstore_bin: Option<PathBuf>,
    pub dcverify_bin: Option<PathBuf>,
    pub dcgrep_bin: Option<PathBuf>,
    pub waylode_mcp_bin: Option<PathBuf>,
    pub source_only: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            devcouncil: None,
            waylode: None,
            manvi: None,
            jarvis: None,
            app: PathBuf::from(DEFAULT_APP_PATH),
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            devmap_bin: None,
            dcstore_bin: None,
            dcverify_bin: None,
            dcgrep_bin: None,
            waylode_mcp_bin: None,
            source_only: false,
        }
    }
}

/// Summarizes a slice of rows into `(ok, summary_line)`.
pub fn summarize(rows: &[Row]) -> (bool, String) {
    let mut matches = 0usize;
    let mut stale = 0usize;
    let mut unverifiable = 0usize;
    let mut absent = 0usize;

    for row in rows {
        match row.verdict {
            Verdict::Match => matches += 1,
            Verdict::Stale => stale += 1,
            Verdict::Unverifiable => unverifiable += 1,
            Verdict::Absent => absent += 1,
        }
    }

    let ok = stale == 0 && unverifiable == 0 && matches > 0;
    let mut parts = Vec::new();
    if matches > 0 {
        parts.push(format!("{matches} match"));
    }
    if stale > 0 {
        parts.push(format!("{stale} stale"));
    }
    if unverifiable > 0 {
        parts.push(format!("{unverifiable} unverifiable"));
    }
    if absent > 0 {
        parts.push(format!("{absent} absent (not checked)"));
    }
    let body = if parts.is_empty() {
        "nothing checked".to_string()
    } else {
        parts.join(" · ")
    };
    (ok, format!("{}: {body}", if ok { "OK" } else { "FAIL" }))
}

/// Auto-discovers sibling repository checkouts relative to `cwd` and env vars.
pub fn discover_checkout(name: &str, env_vars: &[&str], cwd: &Path) -> Option<PathBuf> {
    for var in env_vars {
        if let Ok(val) = std::env::var(var)
            && !val.trim().is_empty()
        {
            let p = PathBuf::from(val);
            if p.exists() {
                return Some(p);
            }
        }
    }
    // Check if cwd itself (or an ancestor) is the checkout
    if is_named_checkout(cwd, name) {
        return Some(cwd.to_path_buf());
    }
    if let Some(parent) = cwd.parent() {
        if is_named_checkout(parent, name) {
            return Some(parent.to_path_buf());
        }
        let sibling = parent.join(name);
        if sibling.exists() {
            return Some(sibling);
        }
        // Waylode checkout may be named GitPulse
        if name == "Waylode" {
            let alt = parent.join("GitPulse");
            if alt.exists() {
                return Some(alt);
            }
        }
        if let Some(grandparent) = parent.parent() {
            let uncle = grandparent.join(name);
            if uncle.exists() {
                return Some(uncle);
            }
            if name == "Waylode" {
                let alt = grandparent.join("GitPulse");
                if alt.exists() {
                    return Some(alt);
                }
            }
        }
    }
    None
}

fn is_named_checkout(dir: &Path, name: &str) -> bool {
    match name {
        "DevCouncil" => dir
            .join("protocols")
            .join("schema-versions")
            .join("v1.json")
            .exists(),
        "Waylode" => dir.join("src-tauri").join("vendored").exists(),
        "Manvi" => dir.join("scripts").join("module-pins.txt").exists(),
        "Jarvis" => dir.join("upstream.lock.json").exists(),
        _ => false,
    }
}

/// Schema constant locations relative to `rust/` (or `src-tauri/vendored/`).
struct CrateConstSpec {
    label: &'static str,
    constant: &'static str,
    rel_path: &'static str,
    allow_pub_crate: bool,
}

const VENDORED_SPECS: &[CrateConstSpec] = &[
    CrateConstSpec {
        label: "devmap store",
        constant: "CURRENT_SCHEMA_VERSION",
        rel_path: "devmap-store/src/schema.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "devmap min_reader",
        constant: "MIN_READER_SCHEMA_VERSION",
        rel_path: "devmap-store/src/schema.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-store",
        constant: "SCHEMA_VERSION",
        rel_path: "dc-store/src/lib.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "workbench",
        constant: "WORKBENCH_SCHEMA",
        rel_path: "dc-store/src/workbench/mod.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "devmap-extract",
        constant: "EXTRACTION_SCHEMA_VERSION",
        rel_path: "devmap-extract/src/cache.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "code_graph",
        constant: "CODE_GRAPH_SCHEMA_VERSION",
        rel_path: "devmap-query/src/code_graph.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "resolution_reuse_epoch",
        constant: "RESOLUTION_REUSE_EPOCH",
        rel_path: "devmap-resolve/src/resolver/resolve_all.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "stack lease",
        constant: "STACK_FORMAT_VERSION",
        rel_path: "devmap-query/src/stacked.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "host contract",
        constant: "HOST_CONTRACT_VERSION",
        rel_path: "devmap-query/src/contract.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "csr graph",
        constant: "DC_GRAPH_VERSION",
        rel_path: "devmap-store/src/csr/graph.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-evidence",
        constant: "SCHEMA_VERSION",
        rel_path: "dc-evidence/src/lib.rs",
        allow_pub_crate: false,
    },
];

fn expected_for_label(owner: &OwnerSchemas, label: &str) -> i64 {
    match label {
        "devmap store" => owner.store,
        "devmap min_reader" => owner.min_reader_store,
        "dc-store" => owner.dc_store,
        "workbench" => owner.workbench,
        "devmap-extract" => owner.extract,
        "code_graph" => owner.code_graph,
        "resolution_reuse_epoch" => owner.resolution_reuse_epoch,
        "stack lease" => owner.lease,
        "host contract" => owner.host_contract,
        "csr graph" => owner.csr_graph,
        "dc-verify" => owner.dc_verify,
        "dc-evidence" => owner.dc_evidence,
        "dc-grep" => owner.dc_grep,
        "dc-grep cache" => owner.dc_grep_cache,
        "dc-grep lexical_store" => owner.dc_grep_lexical_store,
        "dc-grep lexical_encoded" => owner.dc_grep_lexical_encoded,
        _ => unreachable!("unknown schema label {label}"),
    }
}

/// Checks Waylode's vendored crates under `src-tauri/vendored/`.
pub fn vendored_crates_row(waylode_root: Option<&Path>, owner: &OwnerSchemas) -> Row {
    let reader = "Waylode vendored crates".to_string();
    let Some(root) = waylode_root else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "no Waylode checkout found".to_string(),
        };
    };
    let vendored_dir = root.join("src-tauri").join("vendored");
    if !vendored_dir.exists() {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: format!("{} not present", vendored_dir.display()),
        };
    }

    let mut pairs = Vec::with_capacity(VENDORED_SPECS.len());
    for spec in VENDORED_SPECS {
        let full = vendored_dir.join(spec.rel_path);
        let actual = std::fs::read_to_string(&full).ok().and_then(|text| {
            extract_rust_constant_with_visibility(&text, spec.constant, spec.allow_pub_crate)
        });
        pairs.push((spec.label, actual, expected_for_label(owner, spec.label)));
    }
    judge_pairs(reader, &pairs, None)
}

fn git_head(repo: &Path) -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn is_sha40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn parse_manvi_pin(text: &str) -> Option<String> {
    for line in text.lines() {
        let mut cols = line.trim().split('\t');
        let name = cols.next()?;
        let _url = cols.next();
        let rev = cols.next().unwrap_or("");
        if name == "DevCouncil" && is_sha40(rev) {
            return Some(rev.to_string());
        }
    }
    None
}

pub fn parse_jarvis_pin(text: &str) -> Option<String> {
    let doc: serde_json::Value = serde_json::from_str(text).ok()?;
    let rev = doc["devcouncil"]["revision"].as_str()?;
    is_sha40(rev).then(|| rev.to_string())
}

const PIN_SPECS: &[CrateConstSpec] = &[
    CrateConstSpec {
        label: "devmap store",
        constant: "CURRENT_SCHEMA_VERSION",
        rel_path: "devmap-store/src/schema.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "devmap min_reader",
        constant: "MIN_READER_SCHEMA_VERSION",
        rel_path: "devmap-store/src/schema.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "devmap-extract",
        constant: "EXTRACTION_SCHEMA_VERSION",
        rel_path: "devmap-extract/src/cache.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "code_graph",
        constant: "CODE_GRAPH_SCHEMA_VERSION",
        rel_path: "devmap-query/src/code_graph.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "resolution_reuse_epoch",
        constant: "RESOLUTION_REUSE_EPOCH",
        rel_path: "devmap-resolve/src/resolver/resolve_all.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "stack lease",
        constant: "STACK_FORMAT_VERSION",
        rel_path: "devmap-query/src/stacked.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "host contract",
        constant: "HOST_CONTRACT_VERSION",
        rel_path: "devmap-query/src/contract.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "csr graph",
        constant: "DC_GRAPH_VERSION",
        rel_path: "devmap-store/src/csr/graph.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-store",
        constant: "SCHEMA_VERSION",
        rel_path: "dc-store/src/lib.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "workbench",
        constant: "WORKBENCH_SCHEMA",
        rel_path: "dc-store/src/workbench/mod.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-verify",
        constant: "SCHEMA_VERSION",
        rel_path: "dc-verify/src/wire_gen.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-evidence",
        constant: "SCHEMA_VERSION",
        rel_path: "dc-evidence/src/lib.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-grep",
        constant: "SCHEMA_VERSION",
        rel_path: "dc-grep/src/lib.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-grep cache",
        constant: "CACHE_SCHEMA",
        rel_path: "dc-grep/src/index.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-grep lexical_store",
        constant: "SCHEMA",
        rel_path: "dc-grep/src/lexical/store.rs",
        allow_pub_crate: false,
    },
    CrateConstSpec {
        label: "dc-grep lexical_encoded",
        constant: "ENCODED_SCHEMA",
        rel_path: "dc-grep/src/lexical/ingest.rs",
        allow_pub_crate: true,
    },
];

fn pin_row(
    reader: String,
    devcouncil: Option<&Path>,
    head: &str,
    checkout: Option<&Path>,
    rel_pin_file: &str,
    parse_fn: fn(&str) -> Option<String>,
    owner: &OwnerSchemas,
) -> Row {
    let Some(co) = checkout.filter(|p| p.exists()) else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "no checkout found".to_string(),
        };
    };
    let full = co.join(rel_pin_file);
    if !full.exists() {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: format!("{} is missing", full.display()),
        };
    }
    let text = match std::fs::read_to_string(&full) {
        Ok(t) => t,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: format!("{rel_pin_file} is unreadable: {err}"),
            };
        }
    };
    let Some(rev) = parse_fn(&text) else {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: format!("{rel_pin_file} names no DevCouncil commit"),
        };
    };
    let Some(dc) = devcouncil else {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: "no DevCouncil checkout to read the pin from".to_string(),
        };
    };

    let exists = Command::new("git")
        .args(["cat-file", "-e", &format!("{rev}^{{commit}}")])
        .current_dir(dc)
        .output();
    if !exists.map(|o| o.status.success()).unwrap_or(false) {
        return Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: format!("DevCouncil has no commit {rev} here; fetch it to check this pin"),
        };
    }

    let mut pairs = Vec::with_capacity(PIN_SPECS.len());
    for spec in PIN_SPECS {
        let obj = format!("{rev}:rust/{}", spec.rel_path);
        let actual = Command::new("git")
            .args(["show", &obj])
            .current_dir(dc)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let s = String::from_utf8_lossy(&o.stdout);
                extract_rust_constant_with_visibility(&s, spec.constant, spec.allow_pub_crate)
            });
        pairs.push((spec.label, actual, expected_for_label(owner, spec.label)));
    }

    let short_rev = &rev[..8];
    let short_head = if head.len() >= 8 { &head[..8] } else { head };
    let note = if rev == head {
        format!("pins DevCouncil HEAD {short_rev}")
    } else {
        format!("pins {short_rev}, DevCouncil HEAD is {short_head}")
    };
    judge_pairs(reader, &pairs, Some(&note))
}

fn same_real_path(a: Option<&Path>, b: Option<&Path>) -> bool {
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

/// Compares Waylode's copy of `contracts/serve.ops.schema.json` against Manvi's
/// authoritative file byte for byte when both checkouts are available.
pub fn serve_contract_row(waylode_root: Option<&Path>, manvi_root: Option<&Path>) -> Row {
    let reader = "Waylode copy of Manvi's serve contract".to_string();
    let (Some(waylode), Some(manvi)) = (waylode_root, manvi_root) else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "no checkout found".to_string(),
        };
    };
    if !waylode.exists() || !manvi.exists() {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "no checkout found".to_string(),
        };
    }
    let copy_path = waylode.join("contracts").join("serve.ops.schema.json");
    let owned_path = manvi.join("contracts").join("serve.ops.schema.json");
    let owned = match std::fs::read(&owned_path) {
        Ok(b) => b,
        Err(_) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: format!("{} is missing", owned_path.display()),
            };
        }
    };
    let copy = match std::fs::read(&copy_path) {
        Ok(b) => b,
        Err(_) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: format!("{} is missing", copy_path.display()),
            };
        }
    };
    if copy == owned {
        Row {
            reader,
            verdict: Verdict::Match,
            detail: format!("identical to {}", owned_path.display()),
        }
    } else {
        Row {
            reader,
            verdict: Verdict::Stale,
            detail: format!(
                "differs from {}; copy Manvi's file over Waylode's and update the Rust side to it",
                owned_path.display()
            ),
        }
    }
}

/// Runs the full cross-repository parity check and returns a structured report.
pub fn run_parity(opts: &Options) -> ParityReport {
    let owner = OwnerSchemas::compiled();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));

    let devcouncil = opts.devcouncil.clone().or_else(|| {
        discover_checkout(
            "DevCouncil",
            &["WAYLODE_DEVCOUNCIL_ROOT", "GITPULSE_DEVCOUNCIL_ROOT"],
            &cwd,
        )
    });
    let waylode = opts
        .waylode
        .clone()
        .or_else(|| discover_checkout("Waylode", &["WAYLODE_ROOT", "GITPULSE_ROOT"], &cwd));
    let manvi = opts.manvi.clone().or_else(|| {
        discover_checkout(
            "Manvi",
            &["WAYLODE_MANVI_ROOT", "GITPULSE_MANVI_ROOT"],
            &cwd,
        )
    });
    let jarvis = opts.jarvis.clone().or_else(|| {
        discover_checkout(
            "Jarvis",
            &["WAYLODE_JARVIS_ROOT", "GITPULSE_JARVIS_ROOT"],
            &cwd,
        )
    });

    let head = devcouncil.as_deref().map(git_head).unwrap_or_default();

    let mut rows = Vec::new();
    rows.push(verify_manifest(devcouncil.as_deref(), &owner));
    rows.push(vendored_crates_row(waylode.as_deref(), &owner));

    if !opts.source_only {
        let devmap_bin = opts
            .devmap_bin
            .clone()
            .or_else(|| resolve_on_path("devmap"));
        rows.push(devmap_row(
            devmap_bin.as_deref(),
            waylode.as_deref().or(devcouncil.as_deref()),
            &owner,
        ));

        let dcstore_bin = opts
            .dcstore_bin
            .clone()
            .or_else(|| resolve_on_path("dcstore"));
        rows.push(dcstore_row(dcstore_bin.as_deref(), &owner));

        let dcverify_bin = opts
            .dcverify_bin
            .clone()
            .or_else(|| resolve_on_path("dcverify"));
        rows.push(dcverify_row(dcverify_bin.as_deref(), &owner));

        let dcgrep_bin = opts
            .dcgrep_bin
            .clone()
            .or_else(|| resolve_on_path("dcgrep"));
        rows.push(dcgrep_row(dcgrep_bin.as_deref(), &owner));

        let waylode_mcp_bin = opts
            .waylode_mcp_bin
            .clone()
            .or_else(|| resolve_on_path(SERVER_BIN));
        rows.push(mcp_server_row(
            format!("{SERVER_BIN} (PATH)"),
            waylode_mcp_bin.as_deref(),
            "not on PATH",
            opts.timeout,
            false,
            &owner,
        ));

        let legacy_mcp_bin = resolve_on_path(LEGACY_SERVER_BIN);
        if legacy_mcp_bin.is_some()
            && !same_real_path(legacy_mcp_bin.as_deref(), waylode_mcp_bin.as_deref())
        {
            rows.push(mcp_server_row(
                format!("{LEGACY_SERVER_BIN} (PATH, distinct legacy binary)"),
                legacy_mcp_bin.as_deref(),
                "not on PATH",
                opts.timeout,
                true,
                &owner,
            ));
        }

        let app_bin = opts.app.join("Contents").join("MacOS").join(SERVER_BIN);
        let absent_app = format!("no {}", opts.app.display());
        rows.push(mcp_server_row(
            format!("Waylode.app (its bundled {SERVER_BIN})"),
            Some(app_bin.as_path()),
            &absent_app,
            opts.timeout,
            false,
            &owner,
        ));
    }

    rows.push(pin_row(
        "Manvi pin (scripts/module-pins.txt)".to_string(),
        devcouncil.as_deref(),
        &head,
        manvi.as_deref(),
        "scripts/module-pins.txt",
        parse_manvi_pin,
        &owner,
    ));
    rows.push(pin_row(
        "Jarvis pin (upstream.lock.json)".to_string(),
        devcouncil.as_deref(),
        &head,
        jarvis.as_deref(),
        "upstream.lock.json",
        parse_jarvis_pin,
        &owner,
    ));
    rows.push(serve_contract_row(waylode.as_deref(), manvi.as_deref()));

    let expected_digest = dc_compat::manifest_digest();
    rows.push(compat_manifest_row(devcouncil.as_deref(), &expected_digest));
    rows.push(compat_consumer_pin_row(
        "GitPulse dc-compat pin (src-tauri/src/tool_install/compat.rs)",
        waylode.as_deref(),
        "src-tauri/src/tool_install/compat.rs",
        "COMPAT_MANIFEST_DIGEST",
        &expected_digest,
    ));
    rows.push(compat_consumer_pin_row(
        "Manvi dc-compat pin (manvi/cmd/manvi/compat.go)",
        manvi.as_deref(),
        "manvi/cmd/manvi/compat.go",
        "compatManifestDigest",
        &expected_digest,
    ));
    rows.push(compat_consumer_pin_row(
        "Jarvis dc-compat pin (internal/app/compat.go)",
        jarvis.as_deref(),
        "internal/app/compat.go",
        "compatManifestDigest",
        &expected_digest,
    ));

    let (ok, summary) = summarize(&rows);
    ParityReport {
        ok,
        owner,
        devcouncil: devcouncil.map(|p| p.display().to_string()),
        rows,
        summary,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Verifies that `dc-compat`'s embedded manifest digest matches
/// `DevCouncil/protocols/schema-versions/v1.json` on disk.
pub fn compat_manifest_row(devcouncil: Option<&Path>, expected_digest: &str) -> Row {
    let reader = "dc-compat embedded manifest digest".to_string();
    let Some(root) = devcouncil else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "no DevCouncil checkout found".to_string(),
        };
    };
    let path = root
        .join("protocols")
        .join("schema-versions")
        .join("v1.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: format!("{} not present", path.display()),
        };
    };
    let disk_digest = sha256_hex(&bytes);
    if disk_digest == expected_digest {
        Row {
            reader,
            verdict: Verdict::Match,
            detail: format!("embedded digest matches v1.json ({expected_digest})"),
        }
    } else {
        Row {
            reader,
            verdict: Verdict::Stale,
            detail: format!(
                "dc-compat embedded digest {expected_digest} != v1.json digest {disk_digest}"
            ),
        }
    }
}

fn extract_quoted_string_constant(source: &str, name: &str) -> Option<String> {
    let lines: Vec<&str> = source.lines().collect();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || !trimmed.contains(name) {
            continue;
        }
        let Some(pos) = trimmed.find(name) else {
            continue;
        };
        let after = &trimmed[pos + name.len()..];
        let Some(eq_idx) = after.find('=') else {
            continue;
        };
        let mut rhs = after[eq_idx + 1..].trim();
        if rhs.is_empty()
            && let Some(next_line) = lines.get(idx + 1)
        {
            rhs = next_line.trim();
        }
        let Some(start) = rhs.find('"') else {
            continue;
        };
        let rest = &rhs[start + 1..];
        let Some(end) = rest.find('"') else {
            continue;
        };
        let val = rest[..end].trim();
        if !val.is_empty() {
            return Some(val.to_string());
        }
    }
    None
}

/// Verifies that a consumer pins the matching `dc-compat` manifest SHA-256 digest.
pub fn compat_consumer_pin_row(
    reader: &str,
    checkout: Option<&Path>,
    rel_path: &str,
    const_name: &str,
    expected_digest: &str,
) -> Row {
    let reader = reader.to_string();
    let Some(root) = checkout else {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: "checkout not present".to_string(),
        };
    };
    let full = root.join(rel_path);
    if !full.exists() {
        return Row {
            reader,
            verdict: Verdict::Absent,
            detail: format!("{} not present", full.display()),
        };
    }
    let text = match std::fs::read_to_string(&full) {
        Ok(t) => t,
        Err(err) => {
            return Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: format!("unreadable {}: {err}", full.display()),
            };
        }
    };
    if let Some(derived) = extract_derived_compat_digest(root, &text, const_name) {
        return match derived {
            Ok(pinned) if pinned == expected_digest => Row {
                reader,
                verdict: Verdict::Match,
                detail: format!(
                    "{const_name} derived from shared-contracts manifest matches ({pinned})"
                ),
            },
            Ok(pinned) => Row {
                reader,
                verdict: Verdict::Stale,
                detail: format!(
                    "{const_name} derived from shared-contracts manifest pins {pinned}, expected {expected_digest}"
                ),
            },
            Err(reason) => Row {
                reader,
                verdict: Verdict::Unverifiable,
                detail: reason,
            },
        };
    }

    match extract_quoted_string_constant(&text, const_name) {
        Some(pinned) if pinned == expected_digest => Row {
            reader,
            verdict: Verdict::Match,
            detail: format!("{const_name} matches ({pinned})"),
        },
        Some(pinned) => Row {
            reader,
            verdict: Verdict::Stale,
            detail: format!("{const_name} pins {pinned}, expected {expected_digest}"),
        },
        None => Row {
            reader,
            verdict: Verdict::Unverifiable,
            detail: format!("{const_name} not found in {}", full.display()),
        },
    }
}

/// If a consumer derives its `dc-compat` manifest digest from the vendored
/// `@bharathvbcr/shared-contracts` bundle (e.g. `env!("WAYLODE_COMPAT_MANIFEST_DIGEST")`
/// in GitPulse or `serve.CompatManifestDigest` in Manvi), reads the pinned
/// `schema-versions/v1.json` digest from `packages/shared-contracts/manifest.json`.
fn extract_derived_compat_digest(
    root: &Path,
    source: &str,
    const_name: &str,
) -> Option<Result<String, String>> {
    let uses_derived = source.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with("//")
            && trimmed.contains(const_name)
            && (trimmed.contains("WAYLODE_COMPAT_MANIFEST_DIGEST")
                || trimmed.contains("serve.CompatManifestDigest"))
    });
    if !uses_derived {
        return None;
    }
    let manifest_path = root
        .join("packages")
        .join("shared-contracts")
        .join("manifest.json");
    let raw = match std::fs::read_to_string(&manifest_path) {
        Ok(s) => s,
        Err(err) => {
            return Some(Err(format!(
                "unreadable {}: {err}",
                manifest_path.display()
            )));
        }
    };
    let doc: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(err) => {
            return Some(Err(format!(
                "invalid JSON in {}: {err}",
                manifest_path.display()
            )));
        }
    };
    match doc
        .get("files")
        .and_then(|f| f.get("schema-versions/v1.json"))
        .and_then(|v| v.as_str())
    {
        Some(digest) if !digest.trim().is_empty() => Some(Ok(digest.trim().to_string())),
        _ => Some(Err(format!(
            "{} missing files[\"schema-versions/v1.json\"]",
            manifest_path.display()
        ))),
    }
}

/// Runs the focused `--vendor-check` mode for Waylode's `check-vendor-schema.mjs`:
/// verifies that the installed `devmap` CLI agrees with Waylode's vendored
/// crates on `store`, `extract`, AND `lease`.
pub fn run_vendor_check(opts: &Options, allow_missing_cli: bool) -> (VendorCheckReport, u8) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let waylode = opts
        .waylode
        .clone()
        .or_else(|| discover_checkout("Waylode", &["WAYLODE_ROOT", "GITPULSE_ROOT"], &cwd));

    let Some(waylode_root) = waylode else {
        return (
            VendorCheckReport {
                ok: false,
                vendored: 0,
                vendored_schemas: VendorSchemas {
                    store: 0,
                    extract: 0,
                    lease: 0,
                },
                cli: VendorCliInfo {
                    available: false,
                    expected: None,
                    extract: None,
                    lease: None,
                    version_line: None,
                    source: None,
                    reason: None,
                },
                error: Some("no Waylode checkout with src-tauri/vendored found".to_string()),
            },
            2,
        );
    };

    let vendored_dir = waylode_root.join("src-tauri").join("vendored");
    let read_const = |rel: &str, name: &str| -> Result<i64, String> {
        let full = vendored_dir.join(rel);
        let text = std::fs::read_to_string(&full)
            .map_err(|_| format!("missing {}; run bun run vendor", full.display()))?;
        extract_rust_constant(&text, name)
            .ok_or_else(|| format!("{name} not found in {}", full.display()))
    };

    let store = match read_const("devmap-store/src/schema.rs", "CURRENT_SCHEMA_VERSION") {
        Ok(v) => v,
        Err(msg) => {
            return (
                VendorCheckReport {
                    ok: false,
                    vendored: 0,
                    vendored_schemas: VendorSchemas {
                        store: 0,
                        extract: 0,
                        lease: 0,
                    },
                    cli: VendorCliInfo {
                        available: false,
                        expected: None,
                        extract: None,
                        lease: None,
                        version_line: None,
                        source: None,
                        reason: None,
                    },
                    error: Some(msg),
                },
                2,
            );
        }
    };
    let extract = match read_const("devmap-extract/src/cache.rs", "EXTRACTION_SCHEMA_VERSION") {
        Ok(v) => v,
        Err(msg) => {
            return (
                VendorCheckReport {
                    ok: false,
                    vendored: store,
                    vendored_schemas: VendorSchemas {
                        store,
                        extract: 0,
                        lease: 0,
                    },
                    cli: VendorCliInfo {
                        available: false,
                        expected: None,
                        extract: None,
                        lease: None,
                        version_line: None,
                        source: None,
                        reason: None,
                    },
                    error: Some(msg),
                },
                2,
            );
        }
    };
    let lease = match read_const("devmap-query/src/stacked.rs", "STACK_FORMAT_VERSION") {
        Ok(v) => v,
        Err(msg) => {
            return (
                VendorCheckReport {
                    ok: false,
                    vendored: store,
                    vendored_schemas: VendorSchemas {
                        store,
                        extract,
                        lease: 0,
                    },
                    cli: VendorCliInfo {
                        available: false,
                        expected: None,
                        extract: None,
                        lease: None,
                        version_line: None,
                        source: None,
                        reason: None,
                    },
                    error: Some(msg),
                },
                2,
            );
        }
    };

    let vendored_schemas = VendorSchemas {
        store,
        extract,
        lease,
    };

    let devmap_bin = opts
        .devmap_bin
        .clone()
        .or_else(|| resolve_on_path("devmap"));

    let Some(bin) = devmap_bin else {
        let ok = allow_missing_cli;
        return (
            VendorCheckReport {
                ok,
                vendored: store,
                vendored_schemas,
                cli: VendorCliInfo {
                    available: false,
                    expected: None,
                    extract: None,
                    lease: None,
                    version_line: None,
                    source: None,
                    reason: Some("devmap not found".to_string()),
                },
                error: None,
            },
            if ok { 0 } else { 1 },
        );
    };

    let probe = probe_devmap(&bin, Some(&waylode_root));
    if !probe.available {
        let ok = allow_missing_cli;
        return (
            VendorCheckReport {
                ok,
                vendored: store,
                vendored_schemas,
                cli: VendorCliInfo {
                    available: false,
                    expected: None,
                    extract: None,
                    lease: None,
                    version_line: None,
                    source: None,
                    reason: probe.reason,
                },
                error: None,
            },
            if ok { 0 } else { 1 },
        );
    }

    let store_ok = probe.store == Some(store);
    let extract_ok = probe.extract.map(|v| v == extract).unwrap_or(true);
    let lease_ok = probe.lease.map(|v| v == lease).unwrap_or(true);
    let ok = store_ok && extract_ok && lease_ok;

    let report = VendorCheckReport {
        ok,
        vendored: store,
        vendored_schemas,
        cli: VendorCliInfo {
            available: true,
            expected: probe.store,
            extract: probe.extract,
            lease: probe.lease,
            version_line: Some(probe.version_line),
            source: Some(probe.source.to_string()),
            reason: None,
        },
        error: None,
    };
    (report, if ok { 0 } else { 1 })
}

#[cfg(test)]
mod source_only_tests {
    use super::*;

    #[test]
    fn serve_contract_row_detects_match_stale_and_absent() {
        assert_eq!(serve_contract_row(None, None).verdict, Verdict::Absent);

        let dir = std::env::temp_dir().join(format!("dc-parity-contract-{}", std::process::id()));
        let waylode = dir.join("waylode");
        let manvi = dir.join("manvi");
        std::fs::create_dir_all(waylode.join("contracts")).unwrap();
        std::fs::create_dir_all(manvi.join("contracts")).unwrap();

        std::fs::write(
            manvi.join("contracts/serve.ops.schema.json"),
            b"{\"v\":1}\n",
        )
        .unwrap();
        std::fs::write(
            waylode.join("contracts/serve.ops.schema.json"),
            b"{\"v\":1}\n",
        )
        .unwrap();
        assert_eq!(
            serve_contract_row(Some(&waylode), Some(&manvi)).verdict,
            Verdict::Match
        );

        std::fs::write(
            waylode.join("contracts/serve.ops.schema.json"),
            b"{\"v\":0}\n",
        )
        .unwrap();
        assert_eq!(
            serve_contract_row(Some(&waylode), Some(&manvi)).verdict,
            Verdict::Stale
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn source_only_skips_binary_probes() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let devcouncil = manifest_dir.join("../..");
        let opts = Options {
            devcouncil: Some(devcouncil),
            waylode: Some(PathBuf::from("/nonexistent/waylode")),
            manvi: Some(PathBuf::from("/nonexistent/manvi")),
            jarvis: Some(PathBuf::from("/nonexistent/jarvis")),
            source_only: true,
            ..Options::default()
        };
        let report = run_parity(&opts);
        assert!(
            !report
                .rows
                .iter()
                .any(|r| r.reader.contains("(PATH)") || r.reader.contains("Waylode.app")),
            "source_only should skip binary probes: {:?}",
            report.rows
        );
        assert!(
            report.rows.iter().any(
                |r| r.reader == "DevCouncil protocols/schema-versions/v1.json"
                    && r.verdict == Verdict::Match
            ),
            "v1.json manifest row should match: {:?}",
            report.rows
        );
    }
}
