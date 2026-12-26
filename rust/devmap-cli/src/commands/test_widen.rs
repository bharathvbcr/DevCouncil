//! Experimental: tests a call graph cannot reach, added to `devmap blast`.
//!
//! Off unless `DEVMAP_EXP_TEST_SELECTION=1`; see
//! `docs/research/test-selection.md`. On the tuning repositories every change
//! whose failing tests `blast` missed was a Rust one, for three reasons, and
//! each gets one rule:
//!
//! 1. the walk stopped at its depth limit before any test: when it found no
//!    test, walk again, deeper;
//! 2. the failing test sits in the changed file: a changed Rust file with
//!    inline tests selects itself;
//! 3. the failing test runs the compiled program, which no call edge shows:
//!    a change to a package selects the `tests/` of every package that builds a
//!    binary from it, directly or through workspace dependencies.
//!
//! Additions only widen the list. They never touch `complete` or
//! `unavailable`: a wider list is still not a proven one.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use dc_regress::blast::AffectedTestFile;

/// Environment variable gating the widened test selection.
pub(crate) const EXP_TEST_SELECTION_ENV: &str = "DEVMAP_EXP_TEST_SELECTION";

/// Depth of the second walk, taken only when the first found no test.
pub(crate) const DEEP_WALK: u32 = 16;

pub(crate) fn enabled() -> bool {
    std::env::var(EXP_TEST_SELECTION_ENV).is_ok_and(|value| value == "1")
}

struct Package {
    /// Directory relative to the repository root, `""` for the root package.
    dir: String,
    dependencies: BTreeSet<String>,
    builds_binary: bool,
}

fn within(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn join(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        rest.to_string()
    } else {
        format!("{dir}/{rest}")
    }
}

/// Dependency names in a manifest table, following `package = "real-name"`.
/// Development dependencies count: a test build links them too.
fn dependency_names(table: &toml::Table, into: &mut BTreeSet<String>) {
    for key in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(entries) = table.get(key).and_then(toml::Value::as_table) else {
            continue;
        };
        for (name, spec) in entries {
            let real = spec.get("package").and_then(toml::Value::as_str);
            into.insert(real.unwrap_or(name).to_string());
        }
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            dependency_names(target, into);
        }
    }
}

fn packages(manifests: &[(String, String)], files: &[String]) -> BTreeMap<String, Package> {
    let mut found = BTreeMap::new();
    for (path, text) in manifests {
        let Ok(manifest) = text.parse::<toml::Table>() else {
            continue;
        };
        let name = manifest
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str);
        let Some(name) = name else {
            continue;
        };
        let dir = path
            .strip_suffix("Cargo.toml")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        let mut dependencies = BTreeSet::new();
        dependency_names(&manifest, &mut dependencies);
        let (main, bins) = (join(&dir, "src/main.rs"), join(&dir, "src/bin/"));
        let builds_binary = manifest.contains_key("bin")
            || files.iter().any(|f| *f == main || f.starts_with(&bins));
        found.insert(
            name.to_string(),
            Package {
                dir,
                dependencies,
                builds_binary,
            },
        );
    }
    found
}

/// The package whose directory is the longest one containing `path`.
fn owner<'a>(packages: &'a BTreeMap<String, Package>, path: &str) -> Option<&'a str> {
    packages
        .iter()
        .filter(|(_, package)| within(path, &package.dir))
        .max_by_key(|(_, package)| package.dir.len())
        .map(|(name, _)| name.as_str())
}

/// Integration-test files that exercise a binary containing any changed file.
fn black_box_tests(
    packages: &BTreeMap<String, Package>,
    files: &[String],
    changed: &[String],
) -> BTreeSet<String> {
    let mut reached: BTreeSet<&str> = changed
        .iter()
        .filter(|path| path.ends_with(".rs"))
        .filter_map(|path| owner(packages, path))
        .collect();
    let mut queue: Vec<&str> = reached.iter().copied().collect();
    while let Some(name) = queue.pop() {
        for (user, package) in packages {
            if package.dependencies.contains(name) && reached.insert(user) {
                queue.push(user);
            }
        }
    }
    let mut tests = BTreeSet::new();
    for package in reached.iter().filter_map(|name| packages.get(*name)) {
        if package.builds_binary {
            let dir = join(&package.dir, "tests/");
            tests.extend(
                files
                    .iter()
                    .filter(|f| f.starts_with(&dir) && f.ends_with(".rs"))
                    .cloned(),
            );
        }
    }
    tests
}

fn has_inline_tests(source: &str) -> bool {
    source.contains("#[cfg(test)]") || source.contains("#[test]")
}

/// Add rules 2 and 3 to `tests`, which stays sorted nearest first.
pub(crate) fn widen(
    root: &Path,
    changed: &[String],
    depth: u32,
    tests: &mut Vec<AffectedTestFile>,
) -> anyhow::Result<()> {
    if !changed.iter().any(|path| path.ends_with(".rs")) {
        return Ok(());
    }
    let listing = devmap_extract::subprocess::git(root, ["ls-files", "-z"])?.output()?;
    anyhow::ensure!(
        listing.status.success(),
        "{EXP_TEST_SELECTION_ENV}: git ls-files failed ({})",
        listing.status
    );
    let files: Vec<String> = String::from_utf8_lossy(&listing.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect();
    let manifests: Vec<(String, String)> = files
        .iter()
        .filter(|path| *path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
        .filter_map(|path| Some((path.clone(), std::fs::read_to_string(root.join(path)).ok()?)))
        .collect();
    let mut added: BTreeMap<String, u32> =
        black_box_tests(&packages(&manifests, &files), &files, changed)
            .into_iter()
            .map(|path| (path, depth.saturating_add(1)))
            .collect();
    for path in changed.iter().filter(|path| path.ends_with(".rs")) {
        if std::fs::read_to_string(root.join(path)).is_ok_and(|text| has_inline_tests(&text)) {
            added.insert(path.clone(), 0);
        }
    }
    let held: BTreeSet<String> = tests.iter().map(|test| test.path.clone()).collect();
    tests.extend(
        added
            .into_iter()
            .filter(|(path, _)| !held.contains(path))
            .map(|(path, distance)| AffectedTestFile { path, distance }),
    );
    tests.sort_by(|a, b| a.distance.cmp(&b.distance).then(a.path.cmp(&b.path)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn workspace() -> (BTreeMap<String, Package>, Vec<String>) {
        let files = strings(&[
            "crates/core/src/lib.rs",
            "crates/other/src/lib.rs",
            "crates/other/tests/api.rs",
            "src/main.rs",
            "tests/cli.rs",
            "tests/data/input.txt",
        ]);
        let manifests = [
            ("Cargo.toml", "[package]\nname='app'\n[target.'cfg(unix)'.dependencies]\nmid={path='crates/mid'}\n"),
            ("crates/mid/Cargo.toml", "[package]\nname='mid'\n[dependencies]\nalias={package='core-lib',path='../core'}\n"),
            ("crates/core/Cargo.toml", "[package]\nname='core-lib'\n"),
            ("crates/other/Cargo.toml", "[package]\nname='other'\n[dependencies]\ncore-lib='1'\n"),
        ]
        .map(|(path, text)| (path.to_string(), text.to_string()));
        (packages(&manifests, &files), files)
    }

    #[test]
    fn a_library_change_selects_the_tests_of_the_binary_built_from_it() {
        let (packages, files) = workspace();
        let got = black_box_tests(&packages, &files, &strings(&["crates/core/src/lib.rs"]));
        // `other` depends on the change too, but builds no binary: the graph
        // already sees its tests' calls.
        assert_eq!(got.into_iter().collect::<Vec<_>>(), ["tests/cli.rs"]);
    }

    #[test]
    fn a_change_no_binary_contains_selects_nothing() {
        let (packages, files) = workspace();
        assert!(
            black_box_tests(&packages, &files, &strings(&["crates/other/src/lib.rs"])).is_empty()
        );
        assert!(black_box_tests(&packages, &files, &strings(&["README.md"])).is_empty());
    }

    #[test]
    fn the_nearest_package_owns_a_file() {
        let (packages, _) = workspace();
        assert_eq!(owner(&packages, "crates/core/src/lib.rs"), Some("core-lib"));
        assert_eq!(owner(&packages, "crates/corex/src/lib.rs"), Some("app"));
    }
}
