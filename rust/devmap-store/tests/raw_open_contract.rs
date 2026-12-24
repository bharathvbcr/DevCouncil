//! Every place in this crate that opens a file by path, and why none of them can
//! open and close a database a connection of this process is using.
//!
//! A source scan, so it only says "someone looked at this call". What the calls do
//! to SQLite's locks is shown by `raw_opens_keep_sqlite_locks.rs`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Every spelling for opening a file by path. `File::open(` also finds `SafeFile::open(`.
const OPENS: [&str; 10] = [
    "File::open(",
    "File::options(",
    "OpenOptions::new(",
    "fs::read(",
    "fs::read_to_string(",
    "fs::copy(",
    ".open_file(",
    "read_repo_source(",
    "clone_or_copy(",
    "kept_open(",
];

/// `file::function`, how many opens it has, and why they are safe.
const ALLOWED: &[(&str, usize, &str)] = &[
    (
        "csr/graph.rs::open_mmap",
        2,
        "the .csr graph file, which SQLite never opens",
    ),
    (
        "csr/graph.rs::write_to_file",
        1,
        "the directory holding the .csr file, to sync it",
    ),
    (
        "db/delta_reuse.rs::for_each_chunk",
        1,
        "a temporary blob this process spilled",
    ),
    (
        "db/delta_reuse.rs::load_delta_resolver",
        1,
        "the resolver snapshot file",
    ),
    (
        "db/delta_reuse.rs::read_all",
        1,
        "a temporary blob this process spilled",
    ),
    (
        "db/delta_reuse.rs::sha256_regular_file_hex",
        1,
        "the resolver snapshot file",
    ),
    (
        "db/delta_reuse.rs::stage",
        1,
        "creates the staged resolver snapshot",
    ),
    (
        "db/delta_reuse.rs::stage_from_file",
        2,
        "a temporary resolver snapshot, and the staged copy it creates",
    ),
    (
        "db/integrity.rs::read",
        1,
        "-wal, the one file of a WAL database that carries no SQLite lock",
    ),
    (
        "db/integrity.rs::read_watermark_sidecar",
        1,
        "the .fts-watermark file",
    ),
    (
        "db/migrate.rs::backfill_ask_body_fts",
        1,
        "a source file of the indexed repository",
    ),
    (
        "db/open.rs::lock_file_watched",
        1,
        "the .writer.lock file; its lock is an flock",
    ),
    (
        "db/open.rs::open_immutable_snapshot",
        1,
        "a sealed snapshot: nothing writes it, and its connections take no locks",
    ),
    (
        "db/open.rs::validate_database_file",
        1,
        "Windows only, where a lock belongs to the handle that took it",
    ),
    (
        "db/open.rs::writer_lock_holder",
        1,
        "the .writer.lock file, or its .owner file on Windows",
    ),
    (
        "db/write.rs::save_generation_tx",
        2,
        ".devcouncil/boundaries.toml, and a payload file this process spilled",
    ),
    (
        "reuse_cache.rs::check_delta_sidecars_eligible",
        3,
        "the resolution cache's own JSON files",
    ),
    (
        "reuse_cache.rs::check_reuse_binding_and_digests",
        1,
        "the resolution cache's binding file",
    ),
    (
        "reuse_cache.rs::finalize_delta_sidecars_inner",
        1,
        "the resolution cache's fingerprint file",
    ),
    (
        "reuse_cache.rs::load_extractions_chunk",
        1,
        "the resolution cache's extraction file",
    ),
    (
        "reuse_cache.rs::load_resolution_reuse_with_path",
        1,
        "the resolution cache's receipt file",
    ),
    (
        "reuse_cache.rs::lookup_call_site_bytes_batch",
        1,
        "the resolution cache's extraction file",
    ),
    (
        "reuse_cache.rs::open_sidecar_zst_reader",
        1,
        "a resolution cache blob",
    ),
    (
        "reuse_cache.rs::read_binding_blob_digests",
        1,
        "the resolution cache's binding file",
    ),
    (
        "reuse_cache.rs::read_lsp_reuse_blob",
        1,
        "a resolution cache blob",
    ),
    (
        "reuse_cache.rs::read_reuse_blob",
        1,
        "a resolution cache blob",
    ),
    ("reuse_cache.rs::sha256_file", 1, "a language server binary"),
    (
        "seed.rs::clone_or_copy",
        1,
        "its callers are listed here; databases use clone_or_copy_store",
    ),
    (
        "seed.rs::clone_or_copy_file",
        1,
        "creates the new copy; the caller owns the open source",
    ),
    (
        "seed.rs::clone_or_copy_store",
        1,
        "kept_open never closes what it opens",
    ),
    (
        "seed.rs::kept_open",
        2,
        "never closed on unix; Windows locks belong to the handle",
    ),
    (
        "seed.rs::probe_reflink_supported",
        2,
        "a probe file it creates itself",
    ),
    ("seed.rs::seed_artifact", 1, "a derived JSON or .csr file"),
    (
        "seed.rs::seed_directory_cow_with",
        1,
        "files of the resolution cache directory",
    ),
    (
        "seed.rs::seed_reuse_directory",
        1,
        "the resolution cache's binding file",
    ),
    ("seed.rs::try_clone_file", 1, "creates the new copy"),
    (
        "seed.rs::withdraw_unchecked_binding",
        1,
        "the resolution cache's binding file",
    ),
    (
        "source_identities.rs::read_sidecar",
        1,
        "the .source-identities file",
    ),
];

fn rust_files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if path.is_dir() {
            if name != "tests" {
                rust_files(&path, found);
            }
        } else if name.ends_with(".rs") && !name.ends_with("_tests.rs") {
            found.push(path);
        }
    }
}

/// The function `line` declares, if it declares one.
fn declared_function(line: &str) -> Option<&str> {
    let before = line.find("fn ")?;
    if !line[..before].is_empty() && !line[..before].ends_with([' ', '(']) {
        return None;
    }
    let rest = &line[before + 3..];
    let end = rest.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
    (end > 0).then(|| &rest[..end])
}

/// `file::function` to the number of opens in it, tests and comments left out.
fn opens_in_source() -> BTreeMap<String, usize> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_files(&src, &mut files);
    let mut sites = BTreeMap::new();
    for file in files {
        // The list names its files with `/` on every system.
        let name = file
            .strip_prefix(&src)
            .unwrap()
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        let text = std::fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let mut function = "";
        let mut in_tests = false;
        for (at, line) in lines.iter().enumerate() {
            let code = line.trim_start();
            // Skip a test module: rustfmt closes it with a brace in column 0.
            if in_tests {
                in_tests = *line != "}";
                continue;
            }
            if line.starts_with("mod ")
                && line.ends_with('{')
                && lines[..at]
                    .iter()
                    .rev()
                    .take(3)
                    .any(|above| above.starts_with("#[cfg(") && above.contains("test"))
            {
                in_tests = true;
                continue;
            }
            if code.starts_with("//") {
                continue;
            }
            if let Some(declared) = declared_function(line) {
                function = declared;
            }
            let opens: usize = OPENS
                .iter()
                .map(|open| code.matches(open).count())
                .sum::<usize>()
                - code.matches("fn clone_or_copy(").count()
                - code.matches("fn kept_open(").count();
            if opens > 0 {
                *sites.entry(format!("{name}::{function}")).or_insert(0) += opens;
            }
        }
    }
    sites
}

#[test]
fn every_raw_open_is_listed_with_the_reason_it_is_safe() {
    let found = opens_in_source();
    assert!(!found.is_empty(), "the scan read nothing");
    let mut wrong = Vec::new();
    for (site, count) in &found {
        match ALLOWED.iter().find(|(allowed, ..)| allowed == site) {
            Some((_, allowed, _)) if allowed == count => {}
            Some((_, allowed, _)) => {
                wrong.push(format!("{site}: {count} opens, {allowed} listed"));
            }
            None => wrong.push(format!("{site}: {count} opens, not listed")),
        }
    }
    for (site, ..) in ALLOWED {
        if !found.contains_key(*site) {
            wrong.push(format!("{site}: listed, but opens nothing now"));
        }
    }
    assert!(
        wrong.is_empty(),
        "opening and closing a database, or its -shm, drops every SQLite lock this process \
         holds on it. If the file can be neither, add the site with the reason:\n{}",
        wrong.join("\n")
    );
}
