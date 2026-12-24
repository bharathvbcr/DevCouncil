//! Every place in this crate that opens a file by path, and why none of them can
//! open and close a database a connection of this process is using.
//!
//! A source scan, so it only says "someone looked at this call". What the calls do
//! to SQLite's locks is shown by the lock test in
//! `src/workbench/compaction.rs`.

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
    "open_kept(",
];

/// `file::function`, how many opens it has, and why they are safe.
const ALLOWED: &[(&str, usize, &str)] = &[
    (
        "workbench/backups.rs::restore_downgrade_snapshot",
        1,
        "a pre-schema snapshot: nothing writes one, so no lock on it matters",
    ),
    (
        "workbench/compaction.rs::header_freelist",
        1,
        "open_kept never closes what it opens",
    ),
    (
        "workbench/compaction.rs::open_kept",
        2,
        "never closed on unix; Windows locks belong to the handle",
    ),
    (
        "workbench/runs.rs::read_portable_repo_id",
        1,
        "a repository's own identity file",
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
                - code.matches("fn open_kept(").count();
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
