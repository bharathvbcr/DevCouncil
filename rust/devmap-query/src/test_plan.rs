//! Native Rust test-command planner and fail-closed trigger detection.
//!
//! Graduates workspace package discovery and binary integration-test widening
//! into `devmap-query`, adds Go module/package discovery and JS/TS
//! `package.json` ownership, and ports the fail-closed manifest, workflow, and
//! fixture trigger rules from `dctestselect` with zero runtime dependency on Go
//! binaries or DevCouncil-specific workflow exclusions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use crate::model::PlannedTestCommand;

/// Normalize a repository-relative path to forward slashes without leading `./`.
pub fn normalize_rel_path(path: &str) -> String {
    let trimmed = path.trim().replace('\\', "/");
    let stripped = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    stripped.trim_start_matches('/').to_string()
}

/// Extract the file path component from a target that may be `file::symbol` or a
/// plain file path.
pub fn target_file_path(target: &str) -> &str {
    match target.split_once("::") {
        Some((file, _)) => file.trim(),
        None => target.trim(),
    }
}

/// Names paths whose change can alter what any test means without touching a
/// symbol the call graph indexes.
///
/// Ported from `backend/go_orchestrator/cmd/dctestselect/plan.go`
/// (`everythingTrigger`), generalized for any repository layout.
pub fn full_suite_trigger(raw_path: &str) -> Option<String> {
    let p = normalize_rel_path(target_file_path(raw_path));
    if p.is_empty() {
        return None;
    }
    let base = p.rsplit('/').next().unwrap_or(&p);
    match base {
        "Cargo.toml" | "Cargo.lock" | "rust-toolchain.toml" | "rust-toolchain" | "build.rs" => {
            return Some(format!("build definition {p}"));
        }
        "go.mod" | "go.sum" | "go.work" | "go.work.sum" => {
            return Some(format!("Go module definition {p}"));
        }
        "package.json" | "package-lock.json" | "pnpm-lock.yaml" | "yarn.lock" | "tsconfig.json" => {
            return Some(format!("TypeScript build definition {p}"));
        }
        "pyproject.toml" | "requirements.txt" | "pytest.ini" | "setup.cfg" => {
            return Some(format!("Python build definition {p}"));
        }
        "Package.swift" | "Package.resolved" => {
            return Some(format!("Swift package definition {p}"));
        }
        _ => {}
    }
    if p.starts_with(".github/") {
        return Some(format!("workflow or action {p}"));
    }
    for dir in ["testsupport", "testdata", "vendor"] {
        let root_prefix = format!("{dir}/");
        let nested_segment = format!("/{dir}/");
        if p.starts_with(&root_prefix) || p.contains(&nested_segment) {
            return Some(format!("{dir}/ fixture or harness {p}"));
        }
    }
    None
}

/// Collect sorted, deduplicated full-suite trigger reasons for a list of
/// targets or changed file paths.
pub fn detect_full_suite_triggers(targets: &[String]) -> Vec<String> {
    let mut reasons = BTreeSet::new();
    for target in targets {
        if let Some(reason) = full_suite_trigger(target) {
            reasons.insert(reason);
        }
    }
    reasons.into_iter().collect()
}

/// Validate a git revision argument (`since` or `until`), refusing empty
/// strings and values beginning with `-` that git could interpret as flags.
pub fn validate_git_revision(label: &str, rev: &str) -> Result<(), String> {
    if rev.trim().is_empty() {
        return Err(format!(
            "`{label}` must name a git revision and cannot be empty"
        ));
    }
    if rev.starts_with('-') {
        return Err(format!(
            "`{label}` is {rev:?}, which begins with '-': git would read it as an option, \
             not a revision, so it is refused"
        ));
    }
    Ok(())
}

/// List repository-relative changed file paths between `since` and `until`
/// using `git diff --name-only -z <since> <until>`.
///
/// Works even when `until` is an unindexed speculative merge commit that is not
/// checked out in the working tree.
pub fn git_diff_names(repo_root: &Path, since: &str, until: &str) -> anyhow::Result<Vec<String>> {
    validate_git_revision("since", since).map_err(anyhow::Error::msg)?;
    validate_git_revision("until", until).map_err(anyhow::Error::msg)?;
    let output = devmap_extract::subprocess::git(
        repo_root,
        ["diff", "--name-only", "-z", since, until, "--"],
    )?
    .output()?;
    anyhow::ensure!(
        output.status.success(),
        "git diff --name-only {since} {until} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for raw in output.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let s = String::from_utf8_lossy(raw);
        let norm = normalize_rel_path(&s);
        if !norm.is_empty() {
            paths.insert(norm);
        }
    }
    Ok(paths.into_iter().collect())
}

/// Result of native test-command planning over a repository or git tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TestCommandPlan {
    pub full_suite_required: bool,
    pub full_suite_reasons: Vec<String>,
    pub commands: Vec<PlannedTestCommand>,
    /// Binary integration test files widened from Rust workspace package
    /// dependencies (graduated from `test_widen.rs`).
    pub widened_rust_tests: Vec<String>,
}

/// A discovered Rust package in a repository.
#[derive(Debug, Clone)]
pub struct RustPackageInfo {
    pub name: String,
    /// Directory relative to the repository root, `""` for the root package.
    pub dir: String,
    /// Workspace root directory relative to the repository root (`""` for root).
    pub workspace_dir: String,
    pub dependencies: BTreeSet<String>,
    pub builds_binary: bool,
}

fn within(path: &str, dir: &str) -> bool {
    dir.is_empty()
        || path == dir
        || path
            .strip_prefix(dir)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn join_rel(dir: &str, rest: &str) -> String {
    if dir.is_empty() {
        rest.to_string()
    } else {
        format!("{dir}/{rest}")
    }
}

fn display_work_dir(dir: &str) -> String {
    if dir.is_empty() {
        ".".to_string()
    } else {
        dir.to_string()
    }
}

/// Dependency names in a Cargo manifest table, following `package = "real-name"`.
/// Development and build dependencies count because test builds link them too.
fn cargo_dependency_names(table: &toml::Table, into: &mut BTreeSet<String>) {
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
            cargo_dependency_names(target, into);
        }
    }
}

/// Discover Rust packages and their workspace roots from `Cargo.toml` manifests
/// and repository file listing.
pub fn discover_rust_packages(
    manifests: &[(String, String)],
    files: &[String],
) -> BTreeMap<String, RustPackageInfo> {
    let mut workspace_dirs: Vec<String> = Vec::new();
    let mut parsed_manifests: Vec<(String, toml::Table)> = Vec::new();

    for (path, text) in manifests {
        let Ok(manifest) = text.parse::<toml::Table>() else {
            continue;
        };
        let dir = path
            .strip_suffix("Cargo.toml")
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        if manifest.contains_key("workspace") {
            workspace_dirs.push(dir.clone());
        }
        parsed_manifests.push((dir, manifest));
    }

    let mut found = BTreeMap::new();
    for (dir, manifest) in parsed_manifests {
        let Some(name) = manifest
            .get("package")
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
        else {
            continue;
        };
        let mut dependencies = BTreeSet::new();
        cargo_dependency_names(&manifest, &mut dependencies);
        let main = join_rel(&dir, "src/main.rs");
        let bins = join_rel(&dir, "src/bin/");
        let builds_binary = manifest.contains_key("bin")
            || files.iter().any(|f| *f == main || f.starts_with(&bins));

        let workspace_dir = workspace_dirs
            .iter()
            .filter(|ws_dir| within(&dir, ws_dir))
            .max_by_key(|ws_dir| ws_dir.len())
            .cloned()
            .unwrap_or_else(|| dir.clone());

        found.insert(
            name.to_string(),
            RustPackageInfo {
                name: name.to_string(),
                dir,
                workspace_dir,
                dependencies,
                builds_binary,
            },
        );
    }
    found
}

/// The Rust package whose directory is the longest one containing `path`.
pub fn rust_owner<'a>(
    packages: &'a BTreeMap<String, RustPackageInfo>,
    path: &str,
) -> Option<&'a RustPackageInfo> {
    packages
        .values()
        .filter(|pkg| within(path, &pkg.dir))
        .max_by_key(|pkg| pkg.dir.len())
}

/// Reverse-dependency closure of `seed_crates` within `packages`.
fn rust_reverse_closure<'a>(
    packages: &'a BTreeMap<String, RustPackageInfo>,
    seed_crates: &BTreeSet<String>,
) -> BTreeSet<&'a str> {
    let mut reached: BTreeSet<&str> = seed_crates
        .iter()
        .filter_map(|name| packages.get(name).map(|p| p.name.as_str()))
        .collect();
    let mut queue: Vec<&str> = reached.iter().copied().collect();
    while let Some(name) = queue.pop() {
        for (user, pkg) in packages {
            if pkg.dependencies.contains(name) && reached.insert(user.as_str()) {
                queue.push(user.as_str());
            }
        }
    }
    reached
}

/// Integration-test files that exercise a binary containing any changed Rust
/// file (graduated from `devmap-cli/src/commands/test_widen.rs`).
pub fn rust_binary_integration_tests(
    packages: &BTreeMap<String, RustPackageInfo>,
    files: &[String],
    changed: &[String],
) -> BTreeSet<String> {
    let seeds: BTreeSet<String> = changed
        .iter()
        .filter(|path| path.ends_with(".rs"))
        .filter_map(|path| rust_owner(packages, path).map(|p| p.name.clone()))
        .collect();
    let reached = rust_reverse_closure(packages, &seeds);
    let mut tests = BTreeSet::new();
    for pkg in reached.iter().filter_map(|name| packages.get(*name)) {
        if pkg.builds_binary {
            let dir = join_rel(&pkg.dir, "tests/");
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

/// A discovered Go module (`go.mod`).
#[derive(Debug, Clone)]
struct GoModuleInfo {
    module_path: String,
    /// Directory relative to the repository root, `""` for root.
    dir: String,
}

fn parse_go_mod_path(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("module ") {
            let mod_path = rest
                .split("//")
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            if !mod_path.is_empty() {
                return Some(mod_path.to_string());
            }
        }
    }
    None
}

fn go_module_owner<'a>(modules: &'a [GoModuleInfo], path: &str) -> Option<&'a GoModuleInfo> {
    modules
        .iter()
        .filter(|m| within(path, &m.dir))
        .max_by_key(|m| m.dir.len())
}

fn go_package_import_path(module: &GoModuleInfo, file_path: &str) -> String {
    let file_dir = match file_path.rsplit_once('/') {
        Some((dir, _)) => dir,
        None => "",
    };
    let rel = if module.dir.is_empty() {
        file_dir
    } else {
        file_dir
            .strip_prefix(&module.dir)
            .unwrap_or("")
            .trim_start_matches('/')
    };
    if rel.is_empty() {
        module.module_path.clone()
    } else {
        format!("{}/{rel}", module.module_path)
    }
}

/// Extract quoted Go import paths from a `.go` source file.
fn parse_go_imports(source: &str) -> Vec<String> {
    let mut imports = Vec::new();
    let mut in_block = false;
    for raw_line in source.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if in_block {
            if line.starts_with(')') {
                in_block = false;
                continue;
            }
            if let Some(quoted) = extract_quoted(line) {
                imports.push(quoted);
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("import") {
            let rest = rest.trim();
            if rest.starts_with('(') {
                in_block = true;
                if let Some(after_open) = rest.strip_prefix('(') {
                    if let Some(quoted) = extract_quoted(after_open) {
                        imports.push(quoted);
                    }
                    if after_open.contains(')') {
                        in_block = false;
                    }
                }
            } else if let Some(quoted) = extract_quoted(rest) {
                imports.push(quoted);
            }
        }
    }
    imports
}

fn extract_quoted(s: &str) -> Option<String> {
    let start = s.find('"')?;
    let rest = &s[start + 1..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn is_js_ts_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn is_ts_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    [".ts", ".tsx", ".mts", ".cts"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn detect_js_runner(pkg_json: &serde_json::Value) -> Option<(String, Vec<String>)> {
    let test_script = pkg_json
        .get("scripts")
        .and_then(|s| s.get("test"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let has_dep = |name: &str| {
        pkg_json
            .get("devDependencies")
            .and_then(|d| d.get(name))
            .is_some()
            || pkg_json
                .get("dependencies")
                .and_then(|d| d.get(name))
                .is_some()
    };

    if let Some(script) = test_script {
        let runner = if script.contains("vitest") {
            "vitest"
        } else if script.contains("jest") {
            "jest"
        } else if script.contains("node") && script.contains("--test") {
            "node"
        } else {
            "npm"
        };
        return Some((
            runner.to_string(),
            vec!["npm".to_string(), "test".to_string()],
        ));
    }
    if has_dep("vitest") {
        return Some((
            "vitest".to_string(),
            vec!["npx".to_string(), "vitest".to_string(), "run".to_string()],
        ));
    }
    if has_dep("jest") || has_dep("ts-jest") || has_dep("@jest/core") {
        return Some((
            "jest".to_string(),
            vec!["npx".to_string(), "jest".to_string()],
        ));
    }
    None
}

/// Abstract file reader over either a git tree (`git_ref = Some(...)`) or the
/// working tree on disk (`git_ref = None`).
struct TreeReader<'a> {
    repo_root: &'a Path,
    git_ref: Option<&'a str>,
}

impl<'a> TreeReader<'a> {
    fn list_files(&self) -> anyhow::Result<Vec<String>> {
        if let Some(git_ref) = self.git_ref {
            let output = devmap_extract::subprocess::git(
                self.repo_root,
                ["ls-tree", "-r", "--name-only", "-z", git_ref],
            )?
            .output()?;
            anyhow::ensure!(
                output.status.success(),
                "git ls-tree -r --name-only {git_ref} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let mut files = Vec::new();
            for raw in output.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let norm = normalize_rel_path(&String::from_utf8_lossy(raw));
                if !norm.is_empty() {
                    files.push(norm);
                }
            }
            return Ok(files);
        }

        // Prefer `git ls-files` when inside a git repo, falling back to walking
        // the directory tree for non-git fixtures.
        if let Ok(mut cmd) = devmap_extract::subprocess::git(
            self.repo_root,
            [
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        ) {
            if let Ok(output) = cmd.output() {
                if output.status.success() {
                    let mut files = Vec::new();
                    for raw in output.stdout.split(|&b| b == 0) {
                        if raw.is_empty() {
                            continue;
                        }
                        let norm = normalize_rel_path(&String::from_utf8_lossy(raw));
                        if !norm.is_empty() {
                            files.push(norm);
                        }
                    }
                    return Ok(files);
                }
            }
        }

        let mut files = Vec::new();
        walk_dir_rel(self.repo_root, self.repo_root, &mut files)?;
        files.sort();
        Ok(files)
    }

    fn read_to_string(&self, rel_path: &str) -> Option<String> {
        if let Some(git_ref) = self.git_ref {
            let spec = format!("{git_ref}:{rel_path}");
            let output = devmap_extract::subprocess::git(self.repo_root, ["show", &spec])
                .ok()?
                .output()
                .ok()?;
            if output.status.success() {
                return Some(String::from_utf8_lossy(&output.stdout).into_owned());
            }
            return None;
        }
        std::fs::read_to_string(self.repo_root.join(rel_path)).ok()
    }
}

fn walk_dir_rel(root: &Path, dir: &Path, out: &mut Vec<String>) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git" | "target" | "node_modules" | ".devmap"
        ) {
            continue;
        }
        if path.is_dir() {
            walk_dir_rel(root, &path, out)?;
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let norm = normalize_rel_path(&rel.to_string_lossy());
                if !norm.is_empty() {
                    out.push(norm);
                }
            }
        }
    }
    Ok(())
}

/// Plan deterministic runnable test commands from changed files and
/// graph-reached affected test files.
///
/// When `git_ref` is `Some(rev)`, manifests and file listings are read directly
/// from that git tree (supporting unindexed, non-checked-out speculative merge
/// commits). When `None`, manifests are read from `repo_root` on disk.
pub fn plan_test_commands(
    repo_root: &Path,
    git_ref: Option<&str>,
    changed_files: &[String],
    affected_test_files: &[String],
) -> anyhow::Result<TestCommandPlan> {
    let mut plan = TestCommandPlan::default();

    // 1. Fail-closed manifest / workflow / fixture triggers.
    let triggers = detect_full_suite_triggers(changed_files);
    if !triggers.is_empty() {
        plan.full_suite_required = true;
        plan.full_suite_reasons = triggers;
        return Ok(plan);
    }

    let normalized_changed: Vec<String> = changed_files
        .iter()
        .map(|p| normalize_rel_path(target_file_path(p)))
        .filter(|p| !p.is_empty())
        .collect();
    let normalized_affected: Vec<String> = affected_test_files
        .iter()
        .map(|p| normalize_rel_path(p))
        .filter(|p| !p.is_empty())
        .collect();

    if normalized_changed.is_empty() && normalized_affected.is_empty() {
        return Ok(plan);
    }

    let reader = TreeReader { repo_root, git_ref };
    let all_files = reader.list_files()?;

    // 2. Discover Rust packages if any Rust file is involved.
    let has_rust = normalized_changed
        .iter()
        .chain(normalized_affected.iter())
        .any(|p| p.ends_with(".rs"));
    let rust_packages = if has_rust {
        let cargo_manifests: Vec<(String, String)> = all_files
            .iter()
            .filter(|p| *p == "Cargo.toml" || p.ends_with("/Cargo.toml"))
            .filter_map(|p| Some((p.clone(), reader.read_to_string(p)?)))
            .collect();
        discover_rust_packages(&cargo_manifests, &all_files)
    } else {
        BTreeMap::new()
    };

    // 3. Discover Go modules if any Go file is involved.
    let has_go = normalized_changed
        .iter()
        .chain(normalized_affected.iter())
        .any(|p| p.ends_with(".go"));
    let go_modules: Vec<GoModuleInfo> = if has_go {
        all_files
            .iter()
            .filter(|p| *p == "go.mod" || p.ends_with("/go.mod"))
            .filter_map(|p| {
                let text = reader.read_to_string(p)?;
                let module_path = parse_go_mod_path(&text)?;
                let dir = p
                    .strip_suffix("go.mod")
                    .unwrap_or_default()
                    .trim_end_matches('/')
                    .to_string();
                Some(GoModuleInfo { module_path, dir })
            })
            .collect()
    } else {
        Vec::new()
    };

    // Track selected Rust crates (by workspace_dir), Go packages (by go_dir),
    // JS/TS packages (by pkg_dir), and unmapped changed files.
    let mut rust_seed_crates: BTreeSet<String> = BTreeSet::new();
    let mut rust_files_by_ws: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    // go_dir -> (seed_import_paths, contributing_files)
    let mut go_seeds_by_dir: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)> =
        BTreeMap::new();

    // js_pkg_dir -> (runner, argv, pkg_name, is_ts, files)
    struct JsSelection {
        runner: String,
        argv: Vec<String>,
        target: String,
        has_ts: bool,
        files: BTreeSet<String>,
    }
    let mut js_by_dir: BTreeMap<String, JsSelection> = BTreeMap::new();

    let mut unmapped_reasons: BTreeSet<String> = BTreeSet::new();

    let mut place_file = |path: &str, is_changed: bool| {
        if path.ends_with(".rs") {
            if let Some(pkg) = rust_owner(&rust_packages, path) {
                rust_seed_crates.insert(pkg.name.clone());
                rust_files_by_ws
                    .entry(pkg.workspace_dir.clone())
                    .or_default()
                    .insert(path.to_string());
            } else if is_changed {
                unmapped_reasons.insert(format!(
                    "unmapped Rust file {path}: no owning Cargo.toml package resolved"
                ));
            }
        } else if path.ends_with(".go") {
            if let Some(module) = go_module_owner(&go_modules, path) {
                let import_path = go_package_import_path(module, path);
                let entry = go_seeds_by_dir.entry(module.dir.clone()).or_default();
                entry.0.insert(import_path);
                entry.1.insert(path.to_string());
            } else if is_changed {
                unmapped_reasons.insert(format!(
                    "unmapped Go file {path}: no owning go.mod module resolved"
                ));
            }
        } else if is_js_ts_path(path) {
            // Walk up parent directories looking for package.json.
            let mut cur_dir = match path.rsplit_once('/') {
                Some((d, _)) => d.to_string(),
                None => String::new(),
            };
            let mut matched = false;
            loop {
                let manifest_path = join_rel(&cur_dir, "package.json");
                if let Some(text) = reader.read_to_string(&manifest_path) {
                    if let Ok(pkg_json) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some((runner, argv)) = detect_js_runner(&pkg_json) {
                            let target = pkg_json
                                .get("name")
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_string)
                                .unwrap_or_else(|| display_work_dir(&cur_dir));
                            let entry =
                                js_by_dir
                                    .entry(cur_dir.clone())
                                    .or_insert_with(|| JsSelection {
                                        runner,
                                        argv,
                                        target,
                                        has_ts: false,
                                        files: BTreeSet::new(),
                                    });
                            if is_ts_path(path) {
                                entry.has_ts = true;
                            }
                            entry.files.insert(path.to_string());
                            matched = true;
                        }
                    }
                    break;
                }
                if cur_dir.is_empty() {
                    break;
                }
                cur_dir = match cur_dir.rsplit_once('/') {
                    Some((parent, _)) => parent.to_string(),
                    None => String::new(),
                };
            }
            if !matched && is_changed {
                unmapped_reasons.insert(format!(
                    "unmapped JS/TS file {path}: no owning package.json with a recognized test runner resolved"
                ));
            }
        } else if is_changed {
            unmapped_reasons.insert(format!(
                "unmapped file {path}: no owning test package resolved"
            ));
        }
    };

    for path in &normalized_changed {
        place_file(path, true);
    }
    for path in &normalized_affected {
        place_file(path, false);
    }

    if !unmapped_reasons.is_empty() {
        plan.full_suite_required = true;
        plan.full_suite_reasons = unmapped_reasons.into_iter().collect();
        return Ok(plan);
    }

    // 4. Emit Rust commands (one `cargo test -p ...` per workspace, with reverse
    //    dependency closure + binary integration-test widening).
    if !rust_seed_crates.is_empty() {
        let widened =
            rust_binary_integration_tests(&rust_packages, &all_files, &normalized_changed);
        plan.widened_rust_tests = widened.iter().cloned().collect();

        let closure = rust_reverse_closure(&rust_packages, &rust_seed_crates);
        let mut crates_by_ws: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for crate_name in closure {
            if let Some(pkg) = rust_packages.get(crate_name) {
                crates_by_ws
                    .entry(pkg.workspace_dir.clone())
                    .or_default()
                    .insert(pkg.name.clone());
            }
        }
        for test_file in &widened {
            if let Some(pkg) = rust_owner(&rust_packages, test_file) {
                rust_files_by_ws
                    .entry(pkg.workspace_dir.clone())
                    .or_default()
                    .insert(test_file.clone());
            }
        }
        for (ws_dir, crates) in crates_by_ws {
            if crates.is_empty() {
                continue;
            }
            let targets: Vec<String> = crates.into_iter().collect();
            let mut argv = vec!["cargo".to_string(), "test".to_string()];
            for crate_name in &targets {
                argv.push("-p".to_string());
                argv.push(crate_name.clone());
            }
            let files: Vec<String> = rust_files_by_ws
                .remove(&ws_dir)
                .unwrap_or_default()
                .into_iter()
                .collect();
            let reason = format!(
                "cargo test for {} affected crate(s) and workspace dependents",
                targets.len()
            );
            plan.commands.push(PlannedTestCommand {
                kind: "rust".to_string(),
                runner: "cargo".to_string(),
                work_dir: display_work_dir(&ws_dir),
                argv,
                targets,
                files,
                reason,
            });
        }
    }

    // 5. Emit Go commands (one `go test <pkg> ...` per module, with reverse
    //    importer closure within the module).
    for (go_dir, (seed_pkgs, files)) in go_seeds_by_dir {
        let Some(module) = go_modules.iter().find(|m| m.dir == go_dir) else {
            continue;
        };
        // Build intra-module importer map from `.go` files under `go_dir`.
        let mut importers: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut has_tests: BTreeSet<String> = BTreeSet::new();
        for f in all_files
            .iter()
            .filter(|f| f.ends_with(".go") && within(f, &go_dir))
        {
            let pkg_ip = go_package_import_path(module, f);
            if f.ends_with("_test.go") {
                has_tests.insert(pkg_ip.clone());
            }
            if let Some(src) = reader.read_to_string(f) {
                for imp in parse_go_imports(&src) {
                    if imp == module.module_path
                        || imp.starts_with(&format!("{}/", module.module_path))
                    {
                        importers.entry(imp).or_default().insert(pkg_ip.clone());
                    }
                }
            }
        }
        // Reverse-importer closure from seed_pkgs.
        let mut chosen: BTreeSet<String> = seed_pkgs.clone();
        let mut queue: Vec<String> = seed_pkgs.iter().cloned().collect();
        while let Some(pkg) = queue.pop() {
            if let Some(users) = importers.get(&pkg) {
                for user in users {
                    if chosen.insert(user.clone()) {
                        queue.push(user.clone());
                    }
                }
            }
        }
        // Prefer packages with `*_test.go` (matching dctestselect); if none in
        // the closure have test files yet, keep the changed seed packages so
        // `go test` still compiles them.
        let tested: BTreeSet<String> = chosen
            .iter()
            .filter(|ip| has_tests.contains(*ip))
            .cloned()
            .collect();
        let final_pkgs: Vec<String> = if tested.is_empty() {
            seed_pkgs.into_iter().collect()
        } else {
            tested.into_iter().collect()
        };
        if !final_pkgs.is_empty() {
            let mut argv = vec!["go".to_string(), "test".to_string()];
            argv.extend(final_pkgs.iter().cloned());
            let reason = format!(
                "go test for {} affected package(s) and importers",
                final_pkgs.len()
            );
            plan.commands.push(PlannedTestCommand {
                kind: "go".to_string(),
                runner: "go".to_string(),
                work_dir: display_work_dir(&go_dir),
                argv,
                targets: final_pkgs,
                files: files.into_iter().collect(),
                reason,
            });
        }
    }

    // 6. Emit JS/TS package-level commands.
    for (pkg_dir, sel) in js_by_dir {
        let kind = if sel.has_ts {
            "typescript".to_string()
        } else {
            "javascript".to_string()
        };
        let reason = format!(
            "package-level {} test command for {}",
            sel.runner, sel.target
        );
        plan.commands.push(PlannedTestCommand {
            kind,
            runner: sel.runner,
            work_dir: display_work_dir(&pkg_dir),
            argv: sel.argv,
            targets: vec![sel.target],
            files: sel.files.into_iter().collect(),
            reason,
        });
    }

    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_suite_triggers_match_dctestselect_rules() {
        for path in [
            "Cargo.toml",
            "rust/Cargo.lock",
            "rust/devmap-query/Cargo.toml",
            "rust/devmap-query/build.rs",
            "rust-toolchain.toml",
            "go.mod",
            "backend/go_orchestrator/go.sum",
            "go.work",
            "package.json",
            "web/pnpm-lock.yaml",
            "pyproject.toml",
            "Package.swift",
            ".github/workflows/ci.yml",
            ".github/actions/setup/action.yml",
            "rust/testsupport/scratch.rs",
            "rust/testdata/fixture.json",
            "vendor/foo/bar.go",
        ] {
            assert!(
                full_suite_trigger(path).is_some(),
                "{path} must trigger full-suite fallback"
            );
        }

        for path in [
            "rust/devmap-query/src/engine.rs",
            "rust/devmap-query/src/engine.rs::affected_tests",
            "backend/go_orchestrator/dc/policy/eval.go",
            "web/src/app.ts",
            "foo_symbol",
        ] {
            assert!(
                full_suite_trigger(path).is_none(),
                "{path} must not trigger full-suite fallback"
            );
        }
    }

    #[test]
    fn rust_workspace_discovery_and_binary_widening() {
        let files: Vec<String> = [
            "Cargo.toml",
            "crates/core/Cargo.toml",
            "crates/core/src/lib.rs",
            "crates/cli/Cargo.toml",
            "crates/cli/src/main.rs",
            "crates/cli/tests/e2e.rs",
            "crates/other/Cargo.toml",
            "crates/other/src/lib.rs",
            "crates/other/tests/unit.rs",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let manifests = vec![
            (
                "Cargo.toml".to_string(),
                "[workspace]\nmembers = [\"crates/*\"]\n".to_string(),
            ),
            (
                "crates/core/Cargo.toml".to_string(),
                "[package]\nname = \"core-lib\"\n".to_string(),
            ),
            (
                "crates/cli/Cargo.toml".to_string(),
                "[package]\nname = \"app-cli\"\n[dependencies]\ncore = { package = \"core-lib\", path = \"../core\" }\n".to_string(),
            ),
            (
                "crates/other/Cargo.toml".to_string(),
                "[package]\nname = \"other\"\n".to_string(),
            ),
        ];
        let pkgs = discover_rust_packages(&manifests, &files);
        let widened =
            rust_binary_integration_tests(&pkgs, &files, &["crates/core/src/lib.rs".to_string()]);
        assert_eq!(
            widened.into_iter().collect::<Vec<_>>(),
            vec!["crates/cli/tests/e2e.rs"]
        );
    }

    #[test]
    fn parse_go_imports_handles_single_and_grouped_blocks() {
        let src = r#"
package foo

import "fmt"
import (
    "strings"
    alias "example.com/demo/pkg/core" // inline comment
    _ "example.com/demo/pkg/initonly"
)
"#;
        assert_eq!(
            parse_go_imports(src),
            vec![
                "fmt",
                "strings",
                "example.com/demo/pkg/core",
                "example.com/demo/pkg/initonly",
            ]
        );
    }
}
