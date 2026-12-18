use super::{budget_take, search_hit_tokens, StoreQueryEngine};
use crate::model::{Request, ResolutionAvailability};

/// Search every repository in a workspace, labelling each hit with its origin.
///
/// Repositories are queried in registry order and the budget is spent across
/// the union, so a large first repository can exhaust it before a later one is
/// reached. That is reported — `truncated` and `hidden` cover the whole
/// workspace, not one repository — rather than papered over by giving each
/// repository an equal slice, which would silently drop the best matches in a
/// large repository to make room for weak ones in a small one.
pub fn workspace_search(
    workspace: &crate::federate::OpenedWorkspace,
    query: &str,
    token_budget: u32,
    semantic: bool,
) -> anyhow::Result<crate::workspace::FederatedSearch> {
    use crate::workspace::{FederatedHit, FederatedSearch, RepoUnavailable};

    let mut all: Vec<FederatedHit> = Vec::new();
    let mut unavailable: Vec<RepoUnavailable> = Vec::new();
    let mut stale: Vec<RepoUnavailable> = Vec::new();
    let mut queried = 0usize;
    // Matches across the workspace *before* any budget was applied. Counting
    // the union of the returned items instead — which this did — counts what
    // each repository could afford to send, and every repository has already
    // spent its budget by then. A repository with 500 matches that fitted four
    // contributed four, and the federated answer called that the total and set
    // `truncated: false`.
    let mut matched_total = 0u32;

    enum SearchEntryOutcome {
        Unavailable {
            stale: Option<RepoUnavailable>,
            unavailable: RepoUnavailable,
        },
        Matched {
            stale: Option<RepoUnavailable>,
            total: u32,
            hits: Vec<FederatedHit>,
        },
    }

    let outcomes = workspace.map_entries_parallel(|entry| {
        let name = &entry.spec.name;
        // Opened by the one guarded loader: read-only, symlinks refused, roots
        // confined unless the registry is trusted. What it refused is named.
        let opened = match workspace.open_entry(entry) {
            Ok(opened) => opened,
            Err(refused) => {
                return SearchEntryOutcome::Unavailable {
                    stale: None,
                    unavailable: RepoUnavailable {
                        repo: name.clone(),
                        reason: refused.degraded_reason,
                    },
                };
            }
        };
        let stale = opened
            .staleness_reason
            .as_ref()
            .map(|reason| RepoUnavailable {
                repo: name.clone(),
                reason: reason.clone(),
            });
        let engine = StoreQueryEngine::new(&opened.store);
        // Each repository is asked for the *whole* budget's worth of hits; the
        // union is trimmed once at the end. Asking each for a slice would rank
        // within repositories instead of across them.
        //
        // A store that opens but fails to answer `search` / `search_semantic`
        // (e.g. damaged payload or malformed analysis JSON) is a gap in this
        // repository, not a failure for the whole workspace: matching
        // `link_candidates`, record it in `unavailable` so healthy repos still
        // answer.
        let search_result = if semantic {
            engine.search_semantic(query, token_budget)
        } else {
            engine.search(Request {
                query: query.to_string(),
                token_budget,
                min_confidence: 0.0,
                max_depth: 1,
            })
        };
        let response = match search_result {
            Ok(response) => response,
            Err(error) => {
                return SearchEntryOutcome::Unavailable {
                    stale,
                    unavailable: RepoUnavailable {
                        repo: name.clone(),
                        reason: format!(
                            "search against {} could not be completed ({error}), so none of its symbols were examined",
                            opened.db_path.display()
                        ),
                    },
                };
            }
        };
        if let ResolutionAvailability::Unavailable { reason } = &response.resolution {
            return SearchEntryOutcome::Unavailable {
                stale,
                unavailable: RepoUnavailable {
                    repo: name.clone(),
                    reason: reason.clone(),
                },
            };
        }
        let hits = response
            .items
            .into_iter()
            .map(|hit| FederatedHit {
                repo: name.clone(),
                hit,
            })
            .collect();
        SearchEntryOutcome::Matched {
            stale,
            total: response.total,
            hits,
        }
    });

    for outcome in outcomes {
        match outcome {
            SearchEntryOutcome::Unavailable {
                stale: repo_stale,
                unavailable: repo_unavailable,
            } => {
                if let Some(row) = repo_stale {
                    stale.push(row);
                }
                unavailable.push(repo_unavailable);
            }
            SearchEntryOutcome::Matched {
                stale: repo_stale,
                total,
                hits,
            } => {
                if let Some(row) = repo_stale {
                    stale.push(row);
                }
                queried += 1;
                matched_total = matched_total.saturating_add(total);
                all.extend(hits);
            }
        }
    }

    // One ranking across the workspace. Ties break on repository then path so
    // the order is total and identical on every run.
    all.sort_by(|a, b| {
        b.hit
            .score
            .total_cmp(&a.hit.score)
            .then_with(|| a.repo.cmp(&b.repo))
            .then_with(|| a.hit.file_path.cmp(&b.hit.file_path))
            .then_with(|| a.hit.symbol_name.cmp(&b.hit.symbol_name))
    });

    let budgeted = budget_take(all, token_budget, |entry| search_hit_tokens(&entry.hit));
    // `matched_total` counts every match each repository found, so it is never
    // below what was shown; the saturating subtraction is belt-and-braces
    // against a store that miscounts rather than a state this can reach.
    let hidden = matched_total.saturating_sub(budgeted.shown);
    Ok(FederatedSearch {
        items: budgeted.items,
        repos_queried: queried,
        unavailable,
        stale,
        root_confinement: Some(workspace.root_confinement.clone()),
        total: matched_total,
        shown: budgeted.shown,
        hidden,
        truncated: hidden > 0,
    })
}

/// What one repository declares to the others: module prefixes with their
/// evidence, its Rust packages, and what could not be read.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Provided {
    pub(crate) declared: Vec<Declaration>,
    pub(crate) rust_crates: Vec<devmap_extract::RustCrateManifest>,
    pub(crate) gaps: Vec<String>,
}

/// One module prefix a repository declares, where it is declared, and the
/// evidence.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct Declaration {
    pub(crate) prefix: String,
    pub(crate) evidence: String,
    pub(crate) origin: DeclarationOrigin,
}

/// Where a declared prefix lives in its repository, which decides what an
/// import under it reaches.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) enum DeclarationOrigin {
    /// A `go.mod` in this repo-relative directory.
    GoModule { dir: String },
    /// A Python package directory under this repo-relative base (`""` or
    /// `"src"`).
    PythonPackage { base: String },
    /// A root `package.json` name, which says nothing about where inside the
    /// repository an import lands.
    NpmPackage,
    /// A JS/TS workspace sub-package declared via `package.json` `workspaces`
    /// or `pnpm-workspace.yaml` in this repo-relative directory.
    NpmWorkspacePackage { dir: String },
    /// A Maven `pom.xml` group/module in this repo-relative directory.
    MavenModule { dir: String },
    /// A Gradle `build.gradle(.kts)` / `settings.gradle(.kts)` module in this
    /// repo-relative directory.
    GradleModule { dir: String },
    /// A C# `.csproj` project in this repo-relative directory.
    CSharpProject { dir: String },
    /// A Swift `Package.swift` target compiling this repo-relative directory.
    SwiftTarget { dir: String },
    /// A C/C++ `CMakeLists.txt` project or `include/` root in this
    /// repo-relative directory.
    CMakeInclude { dir: String },
    /// A PHP `composer.json` PSR-4 or PSR-0 autoload namespace mapping to this
    /// repo-relative directory.
    PhpNamespace { dir: String },
}

#[cfg(test)]
thread_local! {
    pub(crate) static LIVE_PROVIDED_MODULES_CALLS: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Modules each repository *provides*, and the Rust packages its manifests
/// declare.
///
/// The prefixes come from declarations rather than inferences:
///
/// - Go: every `module` line in every `go.mod`. `import "manvi/dc/store"`
///   resolving to the repository whose `go.mod` says `module manvi` is not a
///   guess, it is how the toolchain resolves it.
/// - Python: top-level package directories — a directory directly under the
///   root, or under `src/`, containing `__init__.py`.
/// - JavaScript: the root `package.json` `name`, which is what a linked
///   checkout is imported by.
///
/// Rust packages are returned for their `path` dependencies, never matched by
/// name (see [`ImportProviders`]).
///
/// What could not be read is the third part of the answer: a `go.mod` walk
/// that failed, a manifest it refused, a directory it could not list, a
/// `package.json` that does not parse. Each of those was an `if let Ok` that
/// dropped the error, so a provider whose `go.mod` was unreadable simply
/// provided nothing and every import of it read as unlinked.
pub(crate) fn provided_modules(root: &std::path::Path) -> Provided {
    #[cfg(test)]
    LIVE_PROVIDED_MODULES_CALLS.with(|c| c.set(c.get() + 1));
    let mut provided: Vec<Declaration> = Vec::new();
    let mut gaps: Vec<String> = Vec::new();

    let canonical_root = settled(root);
    let mut csharp_diag_paths: std::collections::BTreeSet<String> =
        std::collections::BTreeSet::new();

    let (modules, rust_crates) = match devmap_extract::collect_project_manifests(root) {
        Ok(manifests) => {
            for (path, reason) in &manifests.refusals {
                if path.ends_with("go.mod") {
                    gaps.push(format!(
                        "{path} was not read ({reason}), so the module it declares is unknown"
                    ));
                } else if path.ends_with("Cargo.toml") {
                    // A manifest that parsed but names a missing target or
                    // member is recorded as a refusal too, and its package is
                    // still read. Only one that yielded no package can hide a
                    // path dependency; a virtual workspace may, through its
                    // `[workspace.dependencies]`, so the claim is "may".
                    let dir = path.strip_suffix("Cargo.toml").unwrap_or_default();
                    let dir = dir.strip_suffix('/').unwrap_or(dir);
                    if !manifests.rust_crates.iter().any(|krate| krate.dir == dir) {
                        gaps.push(format!(
                            "{path} was refused ({reason}), so a path dependency it declares may be missing"
                        ));
                    }
                } else if path.ends_with("package.json") && path != "package.json" {
                    gaps.push(format!(
                        "{path} was not read ({reason}), so the workspace package it declares is unknown"
                    ));
                } else if path.ends_with("Package.swift") || path.ends_with("project.yml") {
                    gaps.push(format!(
                        "{path} was not read ({reason}), so the Swift targets it declares are unknown"
                    ));
                } else if path.ends_with("composer.json") {
                    gaps.push(format!(
                        "{path} was not read ({reason}), so the PHP namespaces it declares are unknown"
                    ));
                } else if path.ends_with("settings.gradle") || path.ends_with("settings.gradle.kts")
                {
                    gaps.push(format!(
                        "{path} was not read ({reason}), so the Gradle modules it declares are unknown"
                    ));
                } else if path.len() > ".csproj".len()
                    && path[path.len() - ".csproj".len()..].eq_ignore_ascii_case(".csproj")
                {
                    csharp_diag_paths.insert(path.clone());
                    gaps.push(format!(
                        "{path} was not read ({reason}), so the C# namespace it declares is unknown"
                    ));
                }
            }

            // JS/TS workspace sub-packages from `package.json` `workspaces`.
            for wp in &manifests.ts_workspaces {
                if wp.name.is_empty() || wp.dir.is_empty() {
                    continue;
                }
                provided.push(Declaration {
                    prefix: wp.name.clone(),
                    evidence: format!(
                        "{}/package.json declares workspace package `{}`",
                        wp.dir, wp.name
                    ),
                    origin: DeclarationOrigin::NpmWorkspacePackage {
                        dir: wp.dir.clone(),
                    },
                });
            }

            // Swift `Package.swift` / `project.yml` targets.
            for target in &manifests.swift_targets {
                if target.name.is_empty() {
                    continue;
                }
                let dirs: Vec<String> = if target.paths.is_empty() {
                    vec![String::new()]
                } else {
                    target.paths.clone()
                };
                for dir in dirs {
                    let loc = if dir.is_empty() {
                        "repo root".to_string()
                    } else {
                        dir.clone()
                    };
                    provided.push(Declaration {
                        prefix: target.name.clone(),
                        evidence: format!(
                            "Package.swift declares Swift target `{}` in `{loc}`",
                            target.name
                        ),
                        origin: DeclarationOrigin::SwiftTarget { dir },
                    });
                }
            }

            // PHP `composer.json` PSR-4 and PSR-0 autoload entries.
            for composer in &manifests.composer_manifests {
                let manifest_path = if composer.dir.is_empty() {
                    "composer.json".to_string()
                } else {
                    format!("{}/composer.json", composer.dir)
                };
                for entry in &composer.entries {
                    let prefix = entry.prefix.trim_end_matches('\\').trim();
                    if prefix.is_empty() {
                        continue;
                    }
                    let std_label = match entry.standard {
                        devmap_extract::composer::ComposerAutoloadStandard::Psr4 => "PSR-4",
                        devmap_extract::composer::ComposerAutoloadStandard::Psr0 => "PSR-0",
                    };
                    for dir in &entry.paths {
                        let target_desc = if dir.is_empty() {
                            ".".to_string()
                        } else {
                            dir.clone()
                        };
                        provided.push(Declaration {
                            prefix: prefix.to_string(),
                            evidence: format!(
                                "{manifest_path} declares PHP {std_label} autoload `{}` -> `{target_desc}`",
                                entry.prefix
                            ),
                            origin: DeclarationOrigin::PhpNamespace { dir: dir.clone() },
                        });
                    }
                }
            }

            // C# `.csproj` projects.
            for csproj in &manifests.csharp_projects {
                if !csproj.unmodelled_diagnostics.is_empty() {
                    if csharp_diag_paths.insert(csproj.path.clone()) {
                        for diag in &csproj.unmodelled_diagnostics {
                            gaps.push(format!("{}: {diag}", csproj.path));
                        }
                    }
                    continue;
                }
                let full_path = root.join(&csproj.path);
                match read_confined_manifest(&canonical_root, &full_path) {
                    Ok(source) => {
                        for ns in parse_csproj_namespaces(&csproj.path, &source) {
                            provided.push(Declaration {
                                prefix: ns.clone(),
                                evidence: format!(
                                    "{} declares C# project namespace `{ns}`",
                                    csproj.path
                                ),
                                origin: DeclarationOrigin::CSharpProject {
                                    dir: csproj.dir.clone(),
                                },
                            });
                        }
                    }
                    Err(reason) => {
                        if csharp_diag_paths.insert(csproj.path.clone()) {
                            gaps.push(format!(
                                "{} could not be read ({reason}), so the C# namespace it declares is unknown",
                                csproj.path
                            ));
                        }
                    }
                }
            }

            (manifests.go_modules, manifests.rust_crates)
        }
        Err(error) => {
            gaps.push(format!(
                "its project manifests could not be collected: {error}"
            ));
            (Vec::new(), Vec::new())
        }
    };
    for module in modules {
        if module.prefix.is_empty() {
            continue;
        }
        let where_from = if module.dir.is_empty() {
            "go.mod".to_string()
        } else {
            format!("{}/go.mod", module.dir)
        };
        provided.push(Declaration {
            prefix: module.prefix.clone(),
            evidence: format!("{where_from} declares `module {}`", module.prefix),
            origin: DeclarationOrigin::GoModule { dir: module.dir },
        });
    }

    match std::fs::read_dir(root) {
        Err(error) => gaps.push(format!(
            "its root could not be listed for Python packages: {error}"
        )),
        Ok(entries) => {
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') || name == "node_modules" || name == "target" {
                    continue;
                }
                if entry.path().join("__init__.py").is_file() {
                    provided.push(Declaration {
                        evidence: format!("{name}/__init__.py declares a Python package"),
                        prefix: name,
                        origin: DeclarationOrigin::PythonPackage {
                            base: String::new(),
                        },
                    });
                }
            }
        }
    }
    // A `src/` layout puts the package one level down, which is where this
    // repository's own `devcouncil` package lives. No `src/` is the ordinary
    // case; a `src/` that cannot be listed is a gap.
    match std::fs::read_dir(root.join("src")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => gaps.push(format!(
            "its src/ could not be listed for Python packages: {error}"
        )),
        Ok(entries) => {
            for entry in entries.flatten() {
                if entry.path().join("__init__.py").is_file() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    provided.push(Declaration {
                        evidence: format!("src/{name}/__init__.py declares a Python package"),
                        prefix: name,
                        origin: DeclarationOrigin::PythonPackage {
                            base: "src".to_string(),
                        },
                    });
                }
            }
        }
    }
    // No `package.json` is the ordinary case; one that will not read or parse
    // is a gap, never an absent name.
    let package_json = root.join("package.json");
    match std::fs::read_to_string(&package_json) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => gaps.push(format!("package.json could not be read: {error}")),
        Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
            Err(error) => gaps.push(format!(
                "package.json is not valid JSON ({error}), so the package it names is unknown"
            )),
            Ok(value) => {
                if let Some(name) = value
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|name| !name.is_empty())
                {
                    provided.push(Declaration {
                        prefix: name.to_string(),
                        // Repository-level evidence: a package name says the
                        // import lands in this checkout, not in which file.
                        evidence: format!(
                            "package.json declares the package `{name}` (repository-level evidence: it does not say which module)"
                        ),
                        origin: DeclarationOrigin::NpmPackage,
                    });
                }
            }
        },
    }

    // pnpm workspace sub-packages (`pnpm-workspace.yaml` at root).
    collect_pnpm_workspace_packages(root, &canonical_root, &mut provided, &mut gaps);

    // Static, root-confined walk for Maven (`pom.xml`), Gradle
    // (`build.gradle`, `build.gradle.kts`), and C/C++ (`CMakeLists.txt` and
    // `include/` roots).
    collect_polyglot_manifests(root, &canonical_root, &mut provided, &mut gaps);

    provided.sort();
    provided.dedup();
    Provided {
        declared: provided,
        rust_crates,
        gaps,
    }
}

/// Maximum size in bytes of any manifest file read statically by [`provided_modules`].
const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
/// Maximum directory depth walked by [`collect_polyglot_manifests`].
const MAX_MANIFEST_WALK_DEPTH: usize = 16;

/// Read a manifest file strictly confined to `canonical_root`, refusing symlinks,
/// non-regular files, oversized files, and paths that escape `canonical_root`.
fn read_confined_manifest(
    canonical_root: &std::path::Path,
    path: &std::path::Path,
) -> Result<String, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() {
        return Err("refused: manifest is a symlink".to_string());
    }
    if !meta.is_file() {
        return Err("refused: manifest is not a regular file".to_string());
    }
    if meta.len() > MAX_MANIFEST_BYTES {
        return Err(format!(
            "refused: manifest exceeds maximum size ({} > {MAX_MANIFEST_BYTES} bytes)",
            meta.len()
        ));
    }
    let resolved = path.canonicalize().map_err(|e| e.to_string())?;
    if !resolved.starts_with(canonical_root) {
        return Err("refused: manifest escapes repository root".to_string());
    }
    std::fs::read_to_string(&resolved).map_err(|e| e.to_string())
}

/// Parse `pnpm-workspace.yaml` at the repository root and discover matching
/// workspace member `package.json` declarations with `Reach::Subtree`.
fn collect_pnpm_workspace_packages(
    root: &std::path::Path,
    canonical_root: &std::path::Path,
    provided: &mut Vec<Declaration>,
    gaps: &mut Vec<String>,
) {
    let pnpm_path = root.join("pnpm-workspace.yaml");
    match std::fs::symlink_metadata(&pnpm_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(e) => {
            gaps.push(format!("pnpm-workspace.yaml could not be inspected: {e}"));
            return;
        }
        Ok(_) => {}
    }
    let source = match read_confined_manifest(canonical_root, &pnpm_path) {
        Ok(text) => text,
        Err(reason) => {
            gaps.push(format!(
                "pnpm-workspace.yaml could not be read ({reason}), so pnpm workspace packages are unknown"
            ));
            return;
        }
    };
    let patterns = match parse_pnpm_workspace_yaml(&source) {
        Ok(patterns) => patterns,
        Err(reason) => {
            gaps.push(format!(
                "pnpm-workspace.yaml could not be parsed ({reason}), so pnpm workspace packages are unknown"
            ));
            return;
        }
    };
    if patterns.is_empty() {
        return;
    }

    let mut include_res: Vec<regex::Regex> = Vec::new();
    let mut exclude_res: Vec<regex::Regex> = Vec::new();
    for raw in &patterns {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (negated, pat) = match trimmed.strip_prefix('!') {
            Some(rest) => (true, rest.trim()),
            None => (false, trimmed),
        };
        let norm = pat
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if norm.is_empty() || norm.contains("..") || norm.starts_with('/') {
            gaps.push(format!(
                "pnpm-workspace.yaml pattern `{trimmed}` is invalid or escapes repository root"
            ));
            continue;
        }
        if let Some(re) = compile_workspace_glob(&norm) {
            if negated {
                exclude_res.push(re);
            } else {
                include_res.push(re);
            }
        }
    }
    if include_res.is_empty() {
        return;
    }

    // Walk subdirectories confined to `canonical_root` (never following symlinks)
    // to find directories matching the pnpm workspace patterns.
    let mut candidate_dirs: Vec<String> = Vec::new();
    collect_dirs_bounded(root, canonical_root, "", 0, &mut candidate_dirs, gaps);

    for rel_dir in candidate_dirs {
        if rel_dir.is_empty() {
            continue;
        }
        let included = include_res.iter().any(|re| re.is_match(&rel_dir));
        let excluded = exclude_res.iter().any(|re| re.is_match(&rel_dir));
        if !included || excluded {
            continue;
        }
        let pkg_path = root.join(&rel_dir).join("package.json");
        match std::fs::symlink_metadata(&pkg_path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                gaps.push(format!(
                    "{rel_dir}/package.json could not be inspected: {e}"
                ));
                continue;
            }
            Ok(_) => {}
        }
        match read_confined_manifest(canonical_root, &pkg_path) {
            Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(val) => {
                    if let Some(name) = val
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .filter(|n| !n.is_empty())
                    {
                        provided.push(Declaration {
                            prefix: name.to_string(),
                            evidence: format!(
                                "{rel_dir}/package.json declares pnpm workspace package `{name}` (via pnpm-workspace.yaml)"
                            ),
                            origin: DeclarationOrigin::NpmWorkspacePackage { dir: rel_dir },
                        });
                    }
                }
                Err(err) => gaps.push(format!(
                    "{rel_dir}/package.json is not valid JSON ({err}), so the pnpm workspace package it names is unknown"
                )),
            },
            Err(reason) => gaps.push(format!(
                "{rel_dir}/package.json could not be read ({reason}), so the pnpm workspace package it names is unknown"
            )),
        }
    }
}

/// Statically parse `packages:` list from `pnpm-workspace.yaml`.
fn parse_pnpm_workspace_yaml(source: &str) -> Result<Vec<String>, String> {
    let mut patterns: Vec<String> = Vec::new();
    let mut found_packages_key = false;
    let mut in_packages_block = false;

    for raw_line in source.lines() {
        let stripped = strip_yaml_comment(raw_line)?;
        let trimmed = stripped.trim();
        if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
            continue;
        }
        let indent = stripped.len() - stripped.trim_start_matches([' ', '\t']).len();
        if indent == 0 && !trimmed.starts_with('-') {
            if let Some(rest) = trimmed.strip_prefix("packages:") {
                found_packages_key = true;
                let rest = rest.trim();
                if rest.is_empty() {
                    in_packages_block = true;
                } else if let Some(inner) = rest.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                {
                    for item in inner.split(',') {
                        let item = item.trim();
                        if item.is_empty() {
                            continue;
                        }
                        patterns.push(unquote_yaml_scalar(item)?);
                    }
                    in_packages_block = false;
                } else {
                    return Err("`packages` must be a YAML sequence".to_string());
                }
            } else {
                in_packages_block = false;
            }
            continue;
        }
        if in_packages_block {
            if let Some(item) = trimmed.strip_prefix('-') {
                let item = item.trim();
                if item.is_empty() {
                    return Err("empty sequence item under `packages`".to_string());
                }
                patterns.push(unquote_yaml_scalar(item)?);
            } else {
                return Err(format!(
                    "unexpected entry `{trimmed}` inside `packages` sequence"
                ));
            }
        }
    }

    if !found_packages_key {
        return Err("missing top-level `packages:` key".to_string());
    }
    Ok(patterns)
}

fn strip_yaml_comment(line: &str) -> Result<String, String> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => {
                out.push(ch);
                escaped = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                out.push(ch);
            }
            '"' if !in_single => {
                in_double = !in_double;
                out.push(ch);
            }
            '#' if !in_single && !in_double => break,
            _ => out.push(ch),
        }
    }
    if in_single || in_double {
        return Err("unterminated quoted string".to_string());
    }
    Ok(out)
}

fn unquote_yaml_scalar(s: &str) -> Result<String, String> {
    if let Some(inner) = s.strip_prefix('\'') {
        let inner = inner
            .strip_suffix('\'')
            .ok_or_else(|| "unterminated single-quoted string".to_string())?;
        Ok(inner.to_string())
    } else if let Some(inner) = s.strip_prefix('"') {
        let inner = inner
            .strip_suffix('"')
            .ok_or_else(|| "unterminated double-quoted string".to_string())?;
        Ok(inner.to_string())
    } else {
        Ok(s.to_string())
    }
}

fn compile_workspace_glob(pattern: &str) -> Option<regex::Regex> {
    let mut re = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if chars.get(i + 1) == Some(&'*') {
                    if chars.get(i + 2) == Some(&'/') {
                        re.push_str("(?:.*/)?");
                        i += 3;
                    } else {
                        re.push_str(".*");
                        i += 2;
                    }
                } else {
                    re.push_str("[^/]*");
                    i += 1;
                }
            }
            '?' => {
                re.push_str("[^/]");
                i += 1;
            }
            c => {
                re.push_str(&regex::escape(&c.to_string()));
                i += 1;
            }
        }
    }
    re.push('$');
    regex::Regex::new(&re).ok()
}

fn should_skip_manifest_dir(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name,
            "node_modules" | "target" | "dist" | "vendor" | "bin" | "obj" | "__pycache__"
        )
}

fn collect_dirs_bounded(
    dir: &std::path::Path,
    canonical_root: &std::path::Path,
    rel_dir: &str,
    depth: usize,
    out: &mut Vec<String>,
    gaps: &mut Vec<String>,
) {
    if depth > MAX_MANIFEST_WALK_DEPTH {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            if !rel_dir.is_empty() {
                gaps.push(format!("{rel_dir} could not be listed: {err}"));
            }
            return;
        }
    };
    let mut children: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if should_skip_manifest_dir(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(canonical_root) {
            continue;
        }
        children.push((name, path));
    }
    children.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in children {
        let child_rel = join_rel(rel_dir, &name);
        out.push(child_rel.clone());
        collect_dirs_bounded(&path, canonical_root, &child_rel, depth + 1, out, gaps);
    }
}

/// Static, root-confined walk for Maven (`pom.xml`), Gradle (`build.gradle`,
/// `build.gradle.kts`), and C/C++ (`CMakeLists.txt` and `include/` roots).
fn collect_polyglot_manifests(
    root: &std::path::Path,
    canonical_root: &std::path::Path,
    provided: &mut Vec<Declaration>,
    gaps: &mut Vec<String>,
) {
    collect_polyglot_dir(root, canonical_root, "", 0, provided, gaps);
}

fn collect_polyglot_dir(
    dir: &std::path::Path,
    canonical_root: &std::path::Path,
    rel_dir: &str,
    depth: usize,
    provided: &mut Vec<Declaration>,
    gaps: &mut Vec<String>,
) {
    if depth > MAX_MANIFEST_WALK_DEPTH {
        return;
    }
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) => {
            if !rel_dir.is_empty() {
                gaps.push(format!(
                    "{rel_dir} could not be listed for project manifests: {err}"
                ));
            }
            return;
        }
    };

    let mut subdirs: Vec<(String, std::path::PathBuf)> = Vec::new();
    let mut files: Vec<(String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if matches!(
                name.as_str(),
                "pom.xml" | "build.gradle" | "build.gradle.kts" | "CMakeLists.txt"
            ) {
                let rel_file = join_rel(rel_dir, &name);
                gaps.push(format!(
                    "{rel_file} was refused (symlink), so the module it declares is unknown"
                ));
            }
            continue;
        }
        if meta.is_dir() {
            if should_skip_manifest_dir(&name) {
                continue;
            }
            let Ok(canon) = path.canonicalize() else {
                continue;
            };
            if !canon.starts_with(canonical_root) {
                continue;
            }
            if name == "include" {
                collect_c_include_subdirs(
                    &path,
                    canonical_root,
                    rel_dir,
                    &join_rel(rel_dir, "include"),
                    provided,
                    gaps,
                );
            }
            subdirs.push((name, path));
        } else if meta.is_file() {
            files.push((name, path));
        }
    }

    files.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in files {
        let rel_file = join_rel(rel_dir, &name);
        match name.as_str() {
            "pom.xml" => match read_confined_manifest(canonical_root, &path) {
                Ok(source) => match parse_maven_pom(&source) {
                    Ok(groups) => {
                        for group in groups {
                            provided.push(Declaration {
                                prefix: group.clone(),
                                evidence: format!(
                                    "{rel_file} declares Maven group `{group}`"
                                ),
                                origin: DeclarationOrigin::MavenModule {
                                    dir: rel_dir.to_string(),
                                },
                            });
                        }
                    }
                    Err(reason) => gaps.push(format!(
                        "{rel_file} could not be parsed ({reason}), so the Maven group it declares is unknown"
                    )),
                },
                Err(reason) => gaps.push(format!(
                    "{rel_file} could not be read ({reason}), so the Maven group it declares is unknown"
                )),
            },
            "build.gradle" | "build.gradle.kts" => {
                match read_confined_manifest(canonical_root, &path) {
                    Ok(source) => match parse_gradle_build(&source) {
                        Ok(groups) => {
                            for group in groups {
                                provided.push(Declaration {
                                    prefix: group.clone(),
                                    evidence: format!(
                                        "{rel_file} declares Gradle group `{group}`"
                                    ),
                                    origin: DeclarationOrigin::GradleModule {
                                        dir: rel_dir.to_string(),
                                    },
                                });
                            }
                        }
                        Err(reason) => gaps.push(format!(
                            "{rel_file} could not be parsed ({reason}), so the Gradle group it declares is unknown"
                        )),
                    },
                    Err(reason) => gaps.push(format!(
                        "{rel_file} could not be read ({reason}), so the Gradle group it declares is unknown"
                    )),
                }
            }
            "CMakeLists.txt" => match read_confined_manifest(canonical_root, &path) {
                Ok(source) => match parse_cmake_lists(&source) {
                    Ok((projects, include_dirs)) => {
                        for proj in projects {
                            provided.push(Declaration {
                                prefix: proj.clone(),
                                evidence: format!(
                                    "{rel_file} declares CMake project `{proj}`"
                                ),
                                origin: DeclarationOrigin::CMakeInclude {
                                    dir: rel_dir.to_string(),
                                },
                            });
                        }
                        for inc in include_dirs {
                            let inc_path = dir.join(&inc);
                            if let Ok(meta) = std::fs::symlink_metadata(&inc_path) {
                                if !meta.file_type().is_symlink() && meta.is_dir() {
                                    if let Ok(canon) = inc_path.canonicalize() {
                                        if canon.starts_with(canonical_root) {
                                            let rel_inc = join_rel(rel_dir, &inc);
                                            collect_c_include_subdirs(
                                                &inc_path,
                                                canonical_root,
                                                rel_dir,
                                                &rel_inc,
                                                provided,
                                                gaps,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Err(reason) => gaps.push(format!(
                        "{rel_file} could not be parsed ({reason}), so the CMake project/includes it declares are unknown"
                    )),
                },
                Err(reason) => gaps.push(format!(
                    "{rel_file} could not be read ({reason}), so the CMake project/includes it declares are unknown"
                )),
            },
            _ => {}
        }
    }

    subdirs.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, path) in subdirs {
        let child_rel = join_rel(rel_dir, &name);
        collect_polyglot_dir(&path, canonical_root, &child_rel, depth + 1, provided, gaps);
    }
}

/// Discover immediate namespace subdirectories under a C/C++ `include/` root
/// (e.g. `include/mylib/` -> prefix `mylib` reaching `owner_dir`).
fn collect_c_include_subdirs(
    include_dir: &std::path::Path,
    canonical_root: &std::path::Path,
    owner_dir: &str,
    rel_include_dir: &str,
    provided: &mut Vec<Declaration>,
    gaps: &mut Vec<String>,
) {
    let entries = match std::fs::read_dir(include_dir) {
        Ok(entries) => entries,
        Err(err) => {
            gaps.push(format!(
                "{rel_include_dir} could not be listed for C/C++ include roots: {err}"
            ));
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if should_skip_manifest_dir(&name) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Ok(canon) = path.canonicalize() else {
            continue;
        };
        if !canon.starts_with(canonical_root) {
            continue;
        }
        provided.push(Declaration {
            prefix: name.clone(),
            evidence: format!(
                "{rel_include_dir}/{name}/ provides C/C++ header include root `{name}`"
            ),
            origin: DeclarationOrigin::CMakeInclude {
                dir: owner_dir.to_string(),
            },
        });
    }
}

/// Strip `<!-- ... -->` XML comments, returning `Err` if a comment is unclosed.
fn strip_xml_comments(source: &str) -> Result<String, String> {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        let after_start = &rest[start + 4..];
        let Some(end) = after_start.find("-->") else {
            return Err("unclosed XML comment".to_string());
        };
        rest = &after_start[end + 3..];
    }
    out.push_str(rest);
    Ok(out)
}

/// Statically parse `<groupId>` (and `<parent><groupId>` fallback) from Maven `pom.xml`,
/// rejecting malformed/unbalanced XML.
fn parse_maven_pom(source: &str) -> Result<Vec<String>, String> {
    let cleaned = strip_xml_comments(source)?;
    let bytes = cleaned.as_bytes();
    let mut stack: Vec<String> = Vec::new();
    let mut saw_project_root = false;
    let mut direct_group: Option<String> = None;
    let mut parent_group: Option<String> = None;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let Some(close_rel) = cleaned[i + 1..].find('>') else {
                return Err("unclosed XML tag".to_string());
            };
            let tag_content = cleaned[i + 1..i + 1 + close_rel].trim();
            i += close_rel + 2;

            if tag_content.is_empty() {
                return Err("empty XML tag".to_string());
            }
            if tag_content.starts_with('?') || tag_content.starts_with('!') {
                continue;
            }
            if let Some(closing) = tag_content.strip_prefix('/') {
                let tag_name = closing.trim();
                let popped = stack
                    .pop()
                    .ok_or_else(|| format!("unexpected closing tag `</{tag_name}>`"))?;
                if popped != tag_name {
                    return Err(format!(
                        "mismatched XML closing tag `</{tag_name}>` (expected `</{popped}>`)"
                    ));
                }
            } else {
                let self_closing = tag_content.ends_with('/');
                let name_part = tag_content
                    .trim_end_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or_default();
                if name_part.is_empty() {
                    return Err("malformed XML opening tag".to_string());
                }
                if stack.is_empty() && name_part == "project" {
                    saw_project_root = true;
                }
                if !self_closing {
                    stack.push(name_part.to_string());
                }
            }
        } else {
            let next_lt = cleaned[i..].find('<').map_or(bytes.len(), |p| i + p);
            let text = cleaned[i..next_lt].trim();
            if !text.is_empty() && !text.contains("${") {
                if stack.len() == 2 && stack[0] == "project" && stack[1] == "groupId" {
                    direct_group = Some(text.to_string());
                } else if stack.len() == 3
                    && stack[0] == "project"
                    && stack[1] == "parent"
                    && stack[2] == "groupId"
                {
                    parent_group = Some(text.to_string());
                }
            }
            i = next_lt;
        }
    }

    if !stack.is_empty() {
        return Err(format!("unclosed XML tag `<{}>`", stack.last().unwrap()));
    }
    if !saw_project_root {
        return Err("missing `<project>` root element".to_string());
    }

    let mut groups = Vec::new();
    if let Some(g) = direct_group.or(parent_group) {
        if !g.is_empty() {
            groups.push(g);
        }
    }
    Ok(groups)
}

/// Statically parse `group = "..."` / `namespace = "..."` declarations from
/// `build.gradle` or `build.gradle.kts`, rejecting malformed scripts.
fn parse_gradle_build(source: &str) -> Result<Vec<String>, String> {
    // Strip `/* ... */` block comments first.
    let mut no_block = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(start) = rest.find("/*") {
        no_block.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("*/") else {
            return Err("unclosed block comment".to_string());
        };
        rest = &after[end + 2..];
    }
    no_block.push_str(rest);

    let mut brace_depth: i32 = 0;
    let mut groups: Vec<String> = Vec::new();

    for raw_line in no_block.lines() {
        // Strip `//` line comments outside quotes while checking brace balance.
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let mut line = String::with_capacity(raw_line.len());
        let chars: Vec<char> = raw_line.chars().collect();
        let mut idx = 0;
        while idx < chars.len() {
            let ch = chars[idx];
            if escaped {
                line.push(ch);
                escaped = false;
                idx += 1;
                continue;
            }
            if ch == '\\' && (in_single || in_double) {
                line.push(ch);
                escaped = true;
                idx += 1;
                continue;
            }
            if ch == '\'' && !in_double {
                in_single = !in_single;
                line.push(ch);
            } else if ch == '"' && !in_single {
                in_double = !in_double;
                line.push(ch);
            } else if !in_single && !in_double && ch == '/' && chars.get(idx + 1) == Some(&'/') {
                break;
            } else {
                if !in_single && !in_double {
                    if ch == '{' {
                        brace_depth += 1;
                    } else if ch == '}' {
                        brace_depth -= 1;
                        if brace_depth < 0 {
                            return Err("unbalanced closing `}`".to_string());
                        }
                    }
                }
                line.push(ch);
            }
            idx += 1;
        }
        if in_single || in_double {
            return Err("unterminated string literal".to_string());
        }

        let trimmed = line.trim();
        for keyword in ["group", "namespace"] {
            if let Some(after_kw) = trimmed.strip_prefix(keyword) {
                let first = after_kw.chars().next();
                if !matches!(first, Some(' ' | '\t' | '=')) {
                    continue;
                }
                let rhs = after_kw.trim_start().trim_start_matches('=').trim_start();
                let quote = match rhs.chars().next() {
                    Some(q @ ('"' | '\'')) => q,
                    _ => continue,
                };
                if let Some(end) = rhs[1..].find(quote) {
                    let val = rhs[1..1 + end].trim();
                    if !val.is_empty() && !val.contains('$') {
                        groups.push(val.to_string());
                    }
                }
            }
        }
    }

    if brace_depth != 0 {
        return Err("unbalanced `{` brace".to_string());
    }
    groups.sort();
    groups.dedup();
    Ok(groups)
}

/// Extract the C# root namespace (or assembly name, or `.csproj` file stem) from
/// an already-validated `.csproj` XML document.
fn parse_csproj_namespaces(rel_path: &str, source: &str) -> Vec<String> {
    let cleaned = strip_xml_comments(source).unwrap_or_else(|_| source.to_string());
    let extract_tag = |tag: &str| -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = cleaned.find(&open)? + open.len();
        let end = cleaned[start..].find(&close)?;
        let val = cleaned[start..start + end].trim();
        if val.is_empty() || val.contains("$(") {
            None
        } else {
            Some(val.to_string())
        }
    };
    if let Some(root_ns) = extract_tag("RootNamespace") {
        return vec![root_ns];
    }
    if let Some(asm) = extract_tag("AssemblyName") {
        return vec![asm];
    }
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    let stem = if file_name.len() > ".csproj".len()
        && file_name[file_name.len() - ".csproj".len()..].eq_ignore_ascii_case(".csproj")
    {
        &file_name[..file_name.len() - ".csproj".len()]
    } else {
        file_name
    };
    if stem.is_empty() {
        Vec::new()
    } else {
        vec![stem.to_string()]
    }
}

/// Statically parse `project(...)` names and `include_directories` /
/// `target_include_directories` paths from `CMakeLists.txt`.
fn parse_cmake_lists(source: &str) -> Result<(Vec<String>, Vec<String>), String> {
    let mut cleaned = String::with_capacity(source.len());
    let mut paren_depth: i32 = 0;

    for raw_line in source.lines() {
        let mut in_quotes = false;
        let mut escaped = false;
        for ch in raw_line.chars() {
            if escaped {
                cleaned.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' && in_quotes {
                cleaned.push(ch);
                escaped = true;
                continue;
            }
            if ch == '"' {
                in_quotes = !in_quotes;
                cleaned.push(ch);
                continue;
            }
            if ch == '#' && !in_quotes {
                break;
            }
            if !in_quotes {
                if ch == '(' {
                    paren_depth += 1;
                } else if ch == ')' {
                    paren_depth -= 1;
                    if paren_depth < 0 {
                        return Err("unbalanced closing `)`".to_string());
                    }
                }
            }
            cleaned.push(ch);
        }
        if in_quotes {
            return Err("unterminated double-quoted string".to_string());
        }
        cleaned.push('\n');
    }
    if paren_depth != 0 {
        return Err("unclosed `(` in CMake command".to_string());
    }

    let mut projects: Vec<String> = Vec::new();
    let mut include_dirs: Vec<String> = Vec::new();

    let lower = cleaned.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if let Some(open_rel) = cleaned[pos..].find('(') {
            let open_idx = pos + open_rel;
            let prefix_slice = cleaned[pos..open_idx].trim_end();
            let cmd_name = prefix_slice
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();

            // Find matching closing `)`.
            let mut depth = 1i32;
            let mut in_q = false;
            let mut esc = false;
            let mut end_idx = open_idx + 1;
            for (rel_i, ch) in cleaned[open_idx + 1..].char_indices() {
                if esc {
                    esc = false;
                    continue;
                }
                if ch == '\\' && in_q {
                    esc = true;
                    continue;
                }
                if ch == '"' {
                    in_q = !in_q;
                } else if !in_q {
                    if ch == '(' {
                        depth += 1;
                    } else if ch == ')' {
                        depth -= 1;
                        if depth == 0 {
                            end_idx = open_idx + 1 + rel_i;
                            break;
                        }
                    }
                }
            }

            let args_str = &cleaned[open_idx + 1..end_idx];
            let tokens: Vec<String> = args_str
                .split_whitespace()
                .map(|t| t.trim_matches('"').to_string())
                .filter(|t| !t.is_empty())
                .collect();

            if cmd_name == "project" {
                if let Some(first) = tokens.first() {
                    if !first.contains("${") {
                        projects.push(first.clone());
                    }
                }
            } else if cmd_name == "include_directories" || cmd_name == "target_include_directories"
            {
                let start_idx = usize::from(cmd_name == "target_include_directories");
                for tok in tokens.iter().skip(start_idx) {
                    if matches!(
                        tok.as_str(),
                        "PUBLIC" | "PRIVATE" | "INTERFACE" | "SYSTEM" | "BEFORE" | "AFTER"
                    ) {
                        continue;
                    }
                    let norm = tok
                        .strip_prefix("${CMAKE_CURRENT_SOURCE_DIR}/")
                        .or_else(|| tok.strip_prefix("${PROJECT_SOURCE_DIR}/"))
                        .or_else(|| tok.strip_prefix("${CMAKE_SOURCE_DIR}/"))
                        .unwrap_or(tok.as_str())
                        .trim_start_matches("./")
                        .trim_end_matches('/');
                    if !norm.is_empty()
                        && !norm.contains('$')
                        && !norm.contains("..")
                        && !norm.starts_with('/')
                    {
                        include_dirs.push(norm.to_string());
                    }
                }
            }

            pos = end_idx + 1;
        } else {
            break;
        }
    }

    projects.sort();
    projects.dedup();
    include_dirs.sort();
    include_dirs.dedup();
    Ok((projects, include_dirs))
}

/// A Cargo `path` dependency of one crate that lands in another registered
/// repository.
struct RustPathLink {
    /// Repo-relative directory of the depending crate.
    crate_dir: String,
    /// The names the crate's code may spell the dependency by: the entry's key,
    /// and — unless `package = ".."` renamed it — the target crate's `[lib]
    /// name`, which is what Cargo exposes when nothing renames it.
    spellings: Vec<String>,
    to_repo: String,
    /// The target crate's directory, relative to `to_repo`'s root.
    target_dir: String,
    evidence: String,
}

/// Which registered repository an import names, and the declaration that says
/// so.
///
/// The one owner of that question. [`link_candidates`] and
/// `federate_impact` both ask it, so they cannot disagree about whether
/// `use gusset_core::…` reaches gusset — and they did: `links` knew Go and
/// Python only, while `federate` kept its own copy that also matched a root
/// `Cargo.toml` `[package] name` and dropped every read error.
///
/// Two kinds of evidence, each one a toolchain resolves by:
///
/// - a module another repository declares that the specifier names or sits
///   beneath ([`specifier_matches`]);
/// - for a Rust file, a `path` dependency of the file's own crate, spelled by
///   the specifier's first segment, whose path resolves into another
///   repository's root. Anchored where Cargo anchors it: at the manifest that
///   wrote the `path`, which for `workspace = true` is the workspace root.
///
/// A Rust crate *name* is never evidence. DevCouncil's `gusset-engine`
/// builds a library called `gusset`, the same name as the gusset repository's
/// crate, and any repository may publish a crate that shares a crates.io
/// dependency's name; matching on names would link both.
/// How much of a provider repository an import's evidence reaches — the
/// files in it that the import could be naming.
///
/// `federate impact` credits a call to a definition only when the defining
/// file is among them: importing `lib/flags` proves nothing about a symbol in
/// `lib/store`, and scoring it as though it did put a 0.85 on an unrelated
/// call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reach {
    /// The files directly in this repo-relative directory: a Go package.
    Package(String),
    /// A Python module: `<path>.py`, or anything under `<path>/` (a package,
    /// whose `__init__` may re-export from its submodules).
    Module(String),
    /// Everything under this repo-relative directory: a Rust crate.
    Subtree(String),
    /// Anywhere in the repository: a `package.json` name says no more.
    Repository,
}

impl Reach {
    /// Whether the repo-relative `file` is one the import could be naming.
    pub(crate) fn reaches(&self, file: &str) -> bool {
        match self {
            Reach::Package(dir) => file.rsplit_once('/').map_or("", |(parent, _)| parent) == dir,
            Reach::Module(path) => {
                file.strip_suffix(".py") == Some(path.as_str())
                    || file
                        .strip_prefix(path.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            Reach::Subtree(dir) => {
                dir.is_empty()
                    || file
                        .strip_prefix(dir.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            }
            Reach::Repository => true,
        }
    }
}

/// One repository an import reaches, the evidence, and how far into it.
#[derive(Debug, Clone)]
pub(crate) struct Provision<'s> {
    pub(crate) repo: &'s str,
    pub(crate) evidence: &'s str,
    pub(crate) reach: Reach,
}

fn join_rel(base: &str, rest: &str) -> String {
    match (base.is_empty(), rest.is_empty()) {
        (true, _) => rest.to_string(),
        (_, true) => base.to_string(),
        _ => format!("{base}/{rest}"),
    }
}

pub(crate) struct ImportProviders {
    /// `(repo, declaration)`.
    declared: Vec<(String, Declaration)>,
    /// Per depending repository: its Rust packages, and the path dependencies
    /// among them that cross into another registered repository.
    rust: std::collections::BTreeMap<
        String,
        (Vec<devmap_extract::RustCrateManifest>, Vec<RustPathLink>),
    >,
    /// What could not be read while collecting, per repository.
    pub(crate) gaps: Vec<crate::workspace::RepoUnavailable>,
}

/// `path` with `.` and `..` removed by spelling alone, for a path that may not
/// exist (a dependency whose checkout is missing must still be placed).
fn lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;
    let mut out = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// The canonical path when it exists, else the lexical one. Both sides of a
/// containment test go through this, so `/var` and `/private/var` compare as
/// the same directory.
fn settled(path: &std::path::Path) -> std::path::PathBuf {
    let lexical = lexical(path);
    lexical.canonicalize().unwrap_or(lexical)
}

impl ImportProviders {
    /// Read what each `(name, root)` declares. Nothing here opens a store.
    pub(crate) fn collect<'a>(
        repos: impl IntoIterator<Item = (&'a str, &'a std::path::Path)>,
    ) -> Self {
        let empty = std::collections::BTreeMap::new();
        Self::collect_with_cache(repos, &empty)
    }

    /// Like [`Self::collect`], reusing preloaded [`Provided`] declarations from
    /// `.devmap/workspace_index.sqlite` for repositories whose live stamp
    /// matched and falling back to live [`provided_modules`] for the rest.
    pub(crate) fn collect_with_cache<'a>(
        repos: impl IntoIterator<Item = (&'a str, &'a std::path::Path)>,
        cached_provided: &std::collections::BTreeMap<&str, Provided>,
    ) -> Self {
        use crate::workspace::RepoUnavailable;
        let repos: Vec<(&str, &std::path::Path)> = repos.into_iter().collect();
        let roots: Vec<(&str, std::path::PathBuf)> = repos
            .iter()
            .map(|(name, root)| (*name, settled(root)))
            .collect();
        // The registered repository a path lies in: the deepest root holding
        // it, so a repository nested inside another is not taken for its host.
        let owner = |target: &std::path::Path| -> Option<&str> {
            roots
                .iter()
                .filter(|(_, root)| target.starts_with(root))
                .max_by_key(|(_, root)| root.components().count())
                .map(|(name, _)| *name)
        };

        let mut declared = Vec::new();
        let mut gaps = Vec::new();
        // Every repository is read before any link is drawn: a link needs the
        // *target's* crates, to learn the `[lib] name` the code spells.
        let mut read: Vec<(
            &str,
            &std::path::Path,
            Vec<devmap_extract::RustCrateManifest>,
        )> = Vec::new();
        for (name, root) in &repos {
            let Provided {
                declared: modules,
                rust_crates,
                gaps: repo_gaps,
            } = cached_provided
                .get(*name)
                .cloned()
                .unwrap_or_else(|| provided_modules(root));
            gaps.extend(repo_gaps.into_iter().map(|reason| RepoUnavailable {
                repo: (*name).to_string(),
                reason,
            }));
            declared.extend(
                modules
                    .into_iter()
                    .map(|declaration| ((*name).to_string(), declaration)),
            );
            read.push((name, root, rust_crates));
        }
        // `target` relative to repository `repo`'s root.
        let relative_in = |repo: &str, target: &std::path::Path| -> Option<String> {
            let (_, root) = roots.iter().find(|(name, _)| *name == repo)?;
            let rel = target.strip_prefix(root).ok()?;
            Some(rel.to_string_lossy().replace('\\', "/"))
        };
        // The library names of the crate in directory `rel` of repository `repo`.
        let target_names = |repo: &str, rel: &str| -> Vec<String> {
            let Some((_, _, crates)) = read.iter().find(|(name, _, _)| *name == repo) else {
                return Vec::new();
            };
            crates
                .iter()
                .find(|krate| krate.dir == rel)
                .map(|krate| krate.names.clone())
                .unwrap_or_default()
        };

        let mut rust = std::collections::BTreeMap::new();
        for (name, root, rust_crates) in &read {
            let mut links = Vec::new();
            for krate in rust_crates {
                for dependency in &krate.dependencies {
                    let Some(dep_path) = &dependency.path else {
                        continue;
                    };
                    let target = settled(&root.join(&dep_path.base).join(&dep_path.path));
                    let Some(to_repo) = owner(&target) else {
                        continue;
                    };
                    if to_repo == *name {
                        continue;
                    }
                    let declaring = if dep_path.base.is_empty() {
                        "Cargo.toml".to_string()
                    } else {
                        format!("{}/Cargo.toml", dep_path.base)
                    };
                    // The key as Rust spells it (`-` read as `_`), not quoted
                    // from the manifest, which may write `ojas-core`.
                    let package = dependency
                        .package
                        .as_deref()
                        .map(|package| format!(" (package `{package}`)"))
                        .unwrap_or_default();
                    let entry = format!(
                        "the dependency `{}`{package} at path \"{}\"",
                        dependency.name, dep_path.path
                    );
                    let target_dir = relative_in(to_repo, &target).unwrap_or_default();
                    let mut spellings = vec![dependency.name.clone()];
                    if dependency.package.is_none() {
                        spellings.extend(target_names(to_repo, &target_dir));
                    }
                    spellings.sort();
                    spellings.dedup();
                    let evidence = if dep_path.inherited {
                        let member = if krate.dir.is_empty() {
                            "Cargo.toml".to_string()
                        } else {
                            format!("{}/Cargo.toml", krate.dir)
                        };
                        format!(
                            "{member} inherits {entry} from {declaring} [workspace.dependencies], which resolves into `{to_repo}`"
                        )
                    } else {
                        format!("{declaring} declares {entry}, which resolves into `{to_repo}`")
                    };
                    links.push(RustPathLink {
                        crate_dir: krate.dir.clone(),
                        spellings,
                        to_repo: to_repo.to_string(),
                        target_dir,
                        evidence,
                    });
                }
            }
            rust.insert((*name).to_string(), (rust_crates.clone(), links));
        }
        Self {
            declared,
            rust,
            gaps,
        }
    }

    /// Every registered repository other than `from_repo` that the import
    /// `specifier` in `from_file` reaches, each with its evidence and how far
    /// into the repository it reaches.
    pub(crate) fn providers_of<'s>(
        &'s self,
        from_repo: &str,
        from_file: &str,
        specifier: &str,
    ) -> Vec<Provision<'s>> {
        // A top-level Python package the importing repository declares itself
        // is its own: Python finds the project's copy before any other. Go
        // module paths and npm names are unique by construction, so only the
        // Python origin needs this.
        let own_python = |prefix: &str| {
            self.declared.iter().any(|(repo, declaration)| {
                repo == from_repo
                    && declaration.prefix == prefix
                    && matches!(declaration.origin, DeclarationOrigin::PythonPackage { .. })
            })
        };
        let mut out: Vec<Provision<'s>> = self
            .declared
            .iter()
            .filter(|(repo, declaration)| {
                repo != from_repo
                    && specifier_matches(specifier, &declaration.prefix)
                    && !(matches!(declaration.origin, DeclarationOrigin::PythonPackage { .. })
                        && own_python(&declaration.prefix))
            })
            .map(|(repo, declaration)| {
                // `specifier_matches` admits only the prefix itself or a
                // segment beneath it, so the remainder starts at a separator.
                let rest = &specifier[declaration.prefix.len()..];
                let reach = match &declaration.origin {
                    DeclarationOrigin::GoModule { dir } => {
                        Reach::Package(join_rel(dir, rest.trim_start_matches('/')))
                    }
                    DeclarationOrigin::PythonPackage { base } => Reach::Module(join_rel(
                        base,
                        &format!("{}{}", declaration.prefix, rest.replace('.', "/")),
                    )),
                    DeclarationOrigin::NpmPackage => Reach::Repository,
                    DeclarationOrigin::NpmWorkspacePackage { dir }
                    | DeclarationOrigin::MavenModule { dir }
                    | DeclarationOrigin::GradleModule { dir }
                    | DeclarationOrigin::CSharpProject { dir }
                    | DeclarationOrigin::SwiftTarget { dir }
                    | DeclarationOrigin::CMakeInclude { dir }
                    | DeclarationOrigin::PhpNamespace { dir } => Reach::Subtree(dir.clone()),
                };
                Provision {
                    repo: repo.as_str(),
                    evidence: declaration.evidence.as_str(),
                    reach,
                }
            })
            .collect();
        if from_file.ends_with(".rs") {
            if let Some((crates, links)) = self.rust.get(from_repo) {
                let first = specifier
                    .trim_start_matches("::")
                    .split("::")
                    .next()
                    .unwrap_or_default();
                if let Some(krate) = devmap_extract::owning_rust_crate(crates, from_file) {
                    out.extend(
                        links
                            .iter()
                            .filter(|link| {
                                link.crate_dir == krate.dir
                                    && link.spellings.iter().any(|spelling| spelling == first)
                            })
                            .map(|link| Provision {
                                repo: link.to_repo.as_str(),
                                evidence: link.evidence.as_str(),
                                reach: Reach::Subtree(link.target_dir.clone()),
                            }),
                    );
                }
            }
        }
        out
    }

    /// Prefix patterns that could match an import from `from_repo` into any
    /// repository matching `target_repo_filter`, for indexed SQL range scans.
    pub(crate) fn prefix_filter_for(
        &self,
        from_repo: &str,
        target_repo_filter: impl Fn(&str) -> bool,
    ) -> crate::workspace_index::ImportPrefixFilter {
        let mut module_prefixes: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        for (repo, decl) in &self.declared {
            if repo != from_repo && target_repo_filter(repo) && !decl.prefix.is_empty() {
                module_prefixes.insert(decl.prefix.clone());
            }
        }
        let mut rust_spellings: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        if let Some((_, links)) = self.rust.get(from_repo) {
            for link in links {
                if link.to_repo != from_repo && target_repo_filter(&link.to_repo) {
                    for spelling in &link.spellings {
                        if !spelling.is_empty() {
                            rust_spellings.insert(spelling.clone());
                        }
                    }
                }
            }
        }
        crate::workspace_index::ImportPrefixFilter {
            module_prefixes: module_prefixes.into_iter().collect(),
            rust_spellings: rust_spellings.into_iter().collect(),
        }
    }
}

/// Whether `specifier` is satisfied by a module named `prefix`.
///
/// Exact, or a path segment beneath it. `manvi/dc/store` is provided by
/// `manvi`; `manvibench` is not, and matching on a bare `starts_with` would
/// claim it is.
pub(super) fn specifier_matches(specifier: &str, prefix: &str) -> bool {
    if specifier == prefix {
        return true;
    }
    specifier.strip_prefix(prefix).is_some_and(|rest| {
        rest.starts_with('/') || rest.starts_with('.') || rest.starts_with('\\')
    })
}

/// Imports in one repository that another repository declares the module for.
///
/// Reported as *candidates*. A matching module path is strong evidence — for Go
/// it is how the compiler resolves the import — but this does not verify that
/// the imported symbol exists in the target, and it cannot tell a local
/// checkout from a published copy at a different version. Calling these
/// resolved edges would put an unverified claim in the graph beside verified
/// ones.
pub fn link_candidates(
    workspace: &crate::federate::OpenedWorkspace,
) -> anyhow::Result<crate::workspace::LinkCandidates> {
    use crate::workspace::{LinkCandidate, LinkKind, RepoUnavailable};
    use devmap_extract::model::ReferenceKind;

    // Open the materialized workspace index cache strictly read-only if present
    // and valid; any missing, refused, or stale repo falls back to live reads.
    let cache_reader =
        crate::workspace_index::WorkspaceIndexReader::open_read_only(workspace.manifest_path());

    // Open each admitted repository first (in parallel) so we can verify its
    // live `(resolved_root, db_path, generation_id, pending_count)` stamp
    // against `workspace_index.sqlite` and reuse cached `Provided` declarations
    // without walking every repository's directory tree for manifests.
    let opened_entries = workspace.map_entries_parallel(|entry| workspace.open_entry(entry));

    let mut cached_provided: std::collections::BTreeMap<&str, Provided> =
        std::collections::BTreeMap::new();
    if let Some(reader) = &cache_reader {
        for (entry, opened_res) in workspace.entries.iter().zip(&opened_entries) {
            if entry.admitted_root.is_none() {
                continue;
            }
            if let Ok(opened) = opened_res {
                let repo_name = entry.spec.name.as_str();
                if reader
                    .repo_stamp_matches(
                        repo_name,
                        &opened.resolved_root,
                        &opened.db_path,
                        opened.latest_generation,
                        opened.pending_count,
                    )
                    .is_some()
                {
                    if let Some(provided) = reader.repo_provided(repo_name) {
                        cached_provided.insert(repo_name, provided);
                    }
                }
            }
        }
    }

    // What each repository provides, and what of that could not be read.
    // Only an admitted root is read from disk: a root confinement or the
    // symlink guard refused is never walked for its manifests either.
    let providers = ImportProviders::collect_with_cache(
        workspace.entries.iter().filter_map(|entry| {
            entry
                .admitted_root
                .as_deref()
                .map(|root| (entry.spec.name.as_str(), root))
        }),
        &cached_provided,
    );
    let mut coverage_gaps: Vec<RepoUnavailable> = providers.gaps.clone();
    let mut stale: Vec<RepoUnavailable> = Vec::new();
    let mut candidates: Vec<LinkCandidate> = Vec::new();

    // One repository at a time: its extractions are read, reduced to the small
    // records below, and dropped before the next store opens. Holding every
    // repository's extractions at once peaked at 4 GB over a 21-repository
    // registry. Import links need only the providers, which are already known;
    // entry-name links need every repository's entry points, so the strings
    // that might name one are kept and resolved at the end.
    let mut entry_points: std::collections::BTreeMap<String, Vec<(String, String, String)>> =
        std::collections::BTreeMap::new();
    // `(repo, file, name, from_symbol)` for each string that may name a Metal
    // entry point.
    let mut entry_names: Vec<(String, String, String, Option<String>)> = Vec::new();

    // The reader holds one SQLite connection, which is `Send` but not `Sync`,
    // so the parallel workers below share it through a mutex.
    let cache_lock = std::sync::Mutex::new(cache_reader);
    let mut cached_repos: Vec<String> = Vec::new();

    enum LinkEntryOutcome {
        Gap {
            stale: Option<RepoUnavailable>,
            gap: RepoUnavailable,
        },
        Cached {
            stale: Option<RepoUnavailable>,
            candidates: Vec<LinkCandidate>,
            entry_points: Vec<(String, String, String, String)>,
        },
        Examined {
            stale: Option<RepoUnavailable>,
            candidates: Vec<LinkCandidate>,
            entry_points: Vec<(String, String, String, String)>,
            entry_names: Vec<(String, String, String, Option<String>)>,
        },
    }

    // Stream each repository's extractions one row at a time across bounded
    // parallel workers, keeping only matching imports, Metal entry points, and
    // entry-name references while dropping the rest of each `Extraction`
    // immediately. A repository whose cached stamp matches is answered from the
    // workspace index instead. Outcomes are aggregated in deterministic
    // manifest order.
    let opened_slots: Vec<
        std::sync::Mutex<
            Option<Result<crate::federate::OpenedRepo, crate::federate::FederatedDegradedRepo>>,
        >,
    > = opened_entries
        .into_iter()
        .map(|item| std::sync::Mutex::new(Some(item)))
        .collect();
    let outcomes = workspace.map_entries_parallel(|entry| {
        let repo_name = entry.spec.name.as_str();
        let entry_idx = workspace
            .entries
            .iter()
            .position(|candidate| std::ptr::eq(candidate, entry))
            .expect("entry belongs to workspace");
        // A repository whose store is missing, refused or will not open
        // contributes no imports. Recorded, as `workspace_search` records it:
        // this was a `let Ok(Some(..)) else continue`, and a workspace answer
        // assembled from a subset read exactly like the whole.
        let opened = match opened_slots[entry_idx]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .expect("each entry visited once")
        {
            Ok(opened) => opened,
            Err(refused) => {
                let unread = if entry.admitted_root.is_some() {
                    "so none of its imports were examined"
                } else {
                    "so neither its imports nor the modules it declares were examined"
                };
                return LinkEntryOutcome::Gap {
                    stale: None,
                    gap: RepoUnavailable {
                        repo: repo_name.to_string(),
                        reason: format!("{}, {unread}", refused.degraded_reason),
                    },
                };
            }
        };
        let repo_stale = opened
            .staleness_reason
            .as_ref()
            .map(|reason| RepoUnavailable {
                repo: repo_name.to_string(),
                reason: reason.clone(),
            });

        // Cache-hit fast path: verify the cached stamp matches this admitted
        // repository's live (root, db, generation_id, pending_count) and query
        // only matching cross-repo imports + Metal entry points from SQLite
        // without opening or decompressing `file_payloads` in the sibling store.
        {
            let guard = cache_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cache_hit = guard.as_ref().and_then(|reader| {
                reader
                    .repo_stamp_matches(
                        repo_name,
                        &opened.resolved_root,
                        &opened.db_path,
                        opened.latest_generation,
                        opened.pending_count,
                    )
                    .map(|_| reader)
            });
            if let Some(reader) = cache_hit {
                let prefix_filter = providers.prefix_filter_for(repo_name, |_| true);
                if let (Ok(cached_eps), Ok(cached_imports)) = (
                    reader.metal_entry_points(repo_name),
                    reader.imports_matching_prefixes(repo_name, &prefix_filter),
                ) {
                    let mut repo_candidates: Vec<LinkCandidate> = Vec::new();
                    let repo_entry_points: Vec<(String, String, String, String)> = cached_eps
                        .into_iter()
                        .map(|(file_path, name, qualified_name)| {
                            (name, repo_name.to_string(), file_path, qualified_name)
                        })
                        .collect();
                    for item in cached_imports {
                        let specifier = item.import.module_specifier.trim();
                        if specifier.is_empty() || specifier.starts_with('.') {
                            continue;
                        }
                        for Provision {
                            repo: to_repo,
                            evidence,
                            ..
                        } in providers.providers_of(repo_name, &item.file_path, specifier)
                        {
                            repo_candidates.push(LinkCandidate {
                                kind: LinkKind::Import,
                                from_repo: repo_name.to_string(),
                                from_file: item.file_path.clone(),
                                module_specifier: specifier.to_string(),
                                to_repo: to_repo.to_string(),
                                evidence: evidence.to_string(),
                                from_symbol: None,
                                to_symbol: None,
                            });
                        }
                    }
                    return LinkEntryOutcome::Cached {
                        stale: repo_stale,
                        candidates: repo_candidates,
                        entry_points: repo_entry_points,
                    };
                }
            }
        }

        // A store that opens but whose extractions will not decode is the same
        // kind of hole as one that will not open. `?` here failed the whole
        // workspace answer for one damaged repository, discarding the links
        // every healthy repository had.
        let mut repo_candidates: Vec<LinkCandidate> = Vec::new();
        let mut repo_entry_points: Vec<(String, String, String, String)> = Vec::new();
        let mut repo_entry_names: Vec<(String, String, String, Option<String>)> = Vec::new();
        let visited = workspace.visit_extractions(&opened, |extraction| {
            for symbol in extraction.metal_entry_points() {
                repo_entry_points.push((
                    symbol.name.clone(),
                    repo_name.to_string(),
                    extraction.file_path.clone(),
                    symbol.qualified_name.clone(),
                ));
            }
            for reference in &extraction.references {
                if reference.kind != ReferenceKind::EntryName {
                    continue;
                }
                let from_symbol = reference.enclosing_symbol.clone().or_else(|| {
                    reference
                        .assigned_to
                        .as_ref()
                        .map(|binding| format!("{}::{binding}", extraction.file_path))
                });
                repo_entry_names.push((
                    repo_name.to_string(),
                    extraction.file_path.clone(),
                    reference.name.clone(),
                    from_symbol,
                ));
            }
            for import in &extraction.imports {
                // A Python module loaded by file path names a file beside its
                // loader, never a module another repository provides — and
                // `scripts/x.py` would otherwise match a provider of `scripts`.
                if import.path_load.is_some() {
                    continue;
                }
                let specifier = import.module_specifier.trim();
                if specifier.is_empty() || specifier.starts_with('.') {
                    continue;
                }
                // A repository importing its own module is not a
                // cross-repository link; `providers_of` never offers it.
                for Provision {
                    repo: to_repo,
                    evidence,
                    ..
                } in providers.providers_of(repo_name, &extraction.file_path, specifier)
                {
                    repo_candidates.push(LinkCandidate {
                        kind: LinkKind::Import,
                        from_repo: repo_name.to_string(),
                        from_file: extraction.file_path.clone(),
                        module_specifier: specifier.to_string(),
                        to_repo: to_repo.to_string(),
                        evidence: evidence.to_string(),
                        from_symbol: None,
                        to_symbol: None,
                    });
                }
            }
        });
        if let Err(unread) = visited {
            let reason = match unread {
                crate::federate::ExtractionsUnread::Failed(error) => format!(
                    "stored extractions at {} could not be read ({error}), so none of its imports were examined",
                    opened.db_path.display()
                ),
                crate::federate::ExtractionsUnread::Stopped(why) => format!(
                    "not examined: {why} while its extractions were being read, so none of its imports were examined"
                ),
            };
            return LinkEntryOutcome::Gap {
                stale: repo_stale,
                gap: RepoUnavailable {
                    repo: repo_name.to_string(),
                    reason,
                },
            };
        }
        LinkEntryOutcome::Examined {
            stale: repo_stale,
            candidates: repo_candidates,
            entry_points: repo_entry_points,
            entry_names: repo_entry_names,
        }
    });

    let cache_reader = cache_lock
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    for (entry, outcome) in workspace.entries.iter().zip(outcomes) {
        match outcome {
            LinkEntryOutcome::Gap {
                stale: repo_stale,
                gap,
            } => {
                if let Some(row) = repo_stale {
                    stale.push(row);
                }
                coverage_gaps.push(gap);
            }
            LinkEntryOutcome::Cached {
                stale: repo_stale,
                candidates: repo_candidates,
                entry_points: repo_entry_points,
            } => {
                if let Some(row) = repo_stale {
                    stale.push(row);
                }
                candidates.extend(repo_candidates);
                for (name, repo, file_path, qualified_name) in repo_entry_points {
                    entry_points
                        .entry(name)
                        .or_default()
                        .push((repo, file_path, qualified_name));
                }
                cached_repos.push(entry.spec.name.clone());
            }
            LinkEntryOutcome::Examined {
                stale: repo_stale,
                candidates: repo_candidates,
                entry_points: repo_entry_points,
                entry_names: repo_entry_names,
            } => {
                if let Some(row) = repo_stale {
                    stale.push(row);
                }
                candidates.extend(repo_candidates);
                for (name, repo, file_path, qualified_name) in repo_entry_points {
                    entry_points
                        .entry(name)
                        .or_default()
                        .push((repo, file_path, qualified_name));
                }
                entry_names.extend(repo_entry_names);
            }
        }
    }

    // For cache-backed repositories, only query `entry_name_refs` for Metal
    // entry points that actually exist uniquely in the workspace.
    if !entry_points.is_empty() {
        if let Some(reader) = &cache_reader {
            for (ep_name, declarers) in &entry_points {
                if declarers.len() != 1 {
                    continue;
                }
                for repo_name in &cached_repos {
                    if let Ok(refs) = reader.entry_name_refs_for(repo_name, ep_name) {
                        for (from_file, from_symbol) in refs {
                            entry_names.push((
                                repo_name.clone(),
                                from_file,
                                ep_name.clone(),
                                from_symbol,
                            ));
                        }
                    }
                }
            }
        }
    }

    // Strings that name a Metal entry point another repository declares. The
    // resolver's rule, across repositories: the name must be declared by
    // exactly one file in the whole workspace, and not by the naming
    // repository itself — a repository that declares the name resolves it
    // inside its own graph, and two declaring files mean the index cannot say
    // which library the string loads. A string nothing declares is no
    // candidate, as it is no edge.
    for (repo_name, from_file, name, from_symbol) in entry_names {
        let Some([(to_repo, to_file, to_symbol)]) = entry_points.get(&name).map(Vec::as_slice)
        else {
            continue;
        };
        if *to_repo == repo_name {
            continue;
        }
        candidates.push(LinkCandidate {
            kind: LinkKind::EntryName,
            from_repo: repo_name,
            from_file,
            evidence: format!(
                "{to_file} declares the Metal entry point `{name}`, and no other indexed file does"
            ),
            module_specifier: name,
            to_repo: to_repo.clone(),
            from_symbol,
            to_symbol: Some(to_symbol.clone()),
        });
    }
    candidates.sort_by(|a, b| {
        (
            a.kind,
            &a.from_repo,
            &a.from_file,
            &a.module_specifier,
            &a.to_repo,
            &a.from_symbol,
        )
            .cmp(&(
                b.kind,
                &b.from_repo,
                &b.from_file,
                &b.module_specifier,
                &b.to_repo,
                &b.from_symbol,
            ))
    });
    candidates.dedup_by(|a, b| {
        a.kind == b.kind
            && a.from_repo == b.from_repo
            && a.from_file == b.from_file
            && a.module_specifier == b.module_specifier
            && a.to_repo == b.to_repo
            && a.from_symbol == b.from_symbol
    });
    Ok(crate::workspace::LinkCandidates {
        links: candidates,
        coverage_gaps,
        stale,
        root_confinement: Some(workspace.root_confinement.clone()),
    })
}
