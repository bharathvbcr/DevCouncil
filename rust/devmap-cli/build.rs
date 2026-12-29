//! Embed a build identifier: git hash, dirty flag, and UTC time.
//!
//! `--version` and `doctor --json` must name the binary that is running, not
//! just the crate version string. Two installs with the same version and
//! different git hashes is the skew doctor used to miss.

mod build_git;

use build_git::{
    bounded_git, build_id, dirty_env, dirty_state, watched_git_files, watched_sources, GIT_BOUND,
};
use std::ffi::OsStr;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn main() {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR");
    let repo = Path::new(&manifest).join("../..");
    let git = OsStr::new("git");
    let workspace = Path::new(&manifest).join("..");
    let sources = watched_sources(&workspace)
        .unwrap_or_else(|err| panic!("cannot list {}: {err}", workspace.display()));
    for path in watched_git_files(git, &repo, GIT_BOUND)
        .into_iter()
        .chain(sources)
    {
        println!("cargo:rerun-if-changed={}", path.display());
    }

    let hash = bounded_git(git, &repo, &["rev-parse", "--short=12", "HEAD"], GIT_BOUND);
    // `None` is "could not be read in time" (a hung fsmonitor daemon, say), which
    // is not the same claim as clean. With no hash there is no checkout to be
    // dirty or clean, so the state is unknown too.
    let dirty = match hash {
        Some(_) => dirty_state(git, &repo, GIT_BOUND),
        None => None,
    };
    let build_id = build_id(hash.as_deref(), dirty);
    let git_hash = hash.unwrap_or_else(|| "unknown".to_string());
    let build_time = unix_utc();

    println!("cargo:rustc-env=DEVMAP_GIT_HASH={git_hash}");
    println!("cargo:rustc-env=DEVMAP_GIT_DIRTY={}", dirty_env(dirty));
    println!("cargo:rustc-env=DEVMAP_BUILD_TIME={build_time}");
    println!("cargo:rustc-env=DEVMAP_BUILD_ID={build_id}");

    emit_contract_metadata(&repo);
}

fn emit_contract_metadata(repo: &Path) {
    let manifest_path = repo.join("packages/shared-contracts/manifest.json");
    println!("cargo:rerun-if-changed={}", manifest_path.display());
    let raw = std::fs::read_to_string(&manifest_path).unwrap_or_else(|err| {
        panic!(
            "cannot read shared contracts manifest at {}: {err}",
            manifest_path.display()
        )
    });
    let version = extract_json_string(&raw, "version").unwrap_or_else(|| {
        panic!(
            "shared contracts manifest {} missing non-empty \"version\"",
            manifest_path.display()
        )
    });
    let digest = extract_json_string(&raw, "digest").unwrap_or_else(|| {
        panic!(
            "shared contracts manifest {} missing non-empty \"digest\"",
            manifest_path.display()
        )
    });
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        panic!(
            "shared contracts manifest {} has invalid sha256 digest {digest:?}",
            manifest_path.display()
        );
    }
    println!("cargo:rustc-env=DEVMAP_CONTRACT_PACKAGE_VERSION={version}");
    println!("cargo:rustc-env=DEVMAP_CONTRACT_MANIFEST_DIGEST={digest}");
}

fn extract_json_string<'a>(raw: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\"");
    let (_, after_key) = raw.split_once(&needle)?;
    let (_, after_colon) = after_key.split_once(':')?;
    let trimmed = after_colon.trim_start();
    let rest = trimmed.strip_prefix('"')?;
    let (value, _) = rest.split_once('"')?;
    (!value.trim().is_empty()).then_some(value)
}

fn unix_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}
