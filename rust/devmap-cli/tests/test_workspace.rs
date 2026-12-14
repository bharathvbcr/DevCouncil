//! Cross-repository queries over a registry of independently indexed repos.

use devmap_extract::*;
use devmap_query::workspace::{Workspace, WorkspaceRepo};
use devmap_query::*;
use devmap_resolve::*;
use devmap_store::{GenerationWriteOpts, Store};
use std::path::{Path, PathBuf};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("devmap-wsit-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Write a repo on disk and index it into its own store.
fn build_repo(root: &Path, files: &[(&str, &str)]) {
    for (rel, contents) in files {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
    }
    let extractions: Vec<_> = files
        .iter()
        .map(|(rel, contents)| extract_file(rel, contents))
        .collect();
    let mut resolver = Resolver::new();
    resolver.index_extractions(&extractions);
    let resolution = resolver.resolve_all(&extractions).unwrap();
    let analysis = devmap_analyze::analyze(&extractions, &resolution);

    let db = devmap_extract::paths::store_path(root);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    let store = Store::open(&db).unwrap();
    store
        .save_generation_with_opts(
            &extractions,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                affected_paths: Vec::new(),
                deleted_paths: Vec::new(),
                build_started: None,
                repo_root: Some(root.to_string_lossy().into_owned()),
                discovery_refusals: None,
                over_limit: None,
                package_manifests: None,
                verify_every_row: false,
            },
        )
        .unwrap();
}

fn registry(repos: &[(&str, &Path)]) -> Workspace {
    Workspace {
        version: 1,
        repos: repos
            .iter()
            .map(|(name, root)| WorkspaceRepo {
                name: (*name).to_string(),
                root: root.to_path_buf(),
                // Resolved against the repository, exactly as `Workspace::add`
                // records it. A literal here would name a store the fixture
                // above did not build, and the search would then report every
                // repository as having no symbols — a confident zero.
                db: devmap_extract::paths::store_path(root)
                    .strip_prefix(root)
                    .expect("store is inside the repository")
                    .to_string_lossy()
                    .into_owned(),
            })
            .collect(),
    }
}

#[test]
fn a_search_spans_every_registered_repository() {
    let base = scratch("search");
    let a = base.join("svc-a");
    let b = base.join("lib-b");
    build_repo(
        &a,
        &[(
            "main.go",
            "package main\n\nfunc RunService() error {\n\treturn nil\n}\n",
        )],
    );
    build_repo(
        &b,
        &[(
            "store.go",
            "package store\n\nfunc RunStore() error {\n\treturn nil\n}\n",
        )],
    );

    let workspace = registry(&[("svca", &a), ("libb", &b)]);
    let result = workspace_search(
        &OpenedWorkspace::from_registry(&workspace, devmap_query::Freshness::GenerationOnly),
        "Run",
        4000,
        false,
    )
    .unwrap();

    assert_eq!(result.repos_queried, 2);
    assert!(result.unavailable.is_empty(), "{:?}", result.unavailable);
    let repos: std::collections::BTreeSet<&str> =
        result.items.iter().map(|i| i.repo.as_str()).collect();
    assert!(
        repos.contains("svca") && repos.contains("libb"),
        "a federated search returned only one repository: {repos:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A workspace answer assembled from a subset of its repositories is not a
/// workspace answer. The missing ones must be named.
#[test]
fn a_repository_with_no_store_is_reported_not_skipped() {
    let base = scratch("unavailable");
    let a = base.join("svc-a");
    let never_built = base.join("svc-c");
    build_repo(&a, &[("main.go", "package main\n\nfunc RunService() {}\n")]);
    std::fs::create_dir_all(&never_built).unwrap();

    let workspace = registry(&[("svca", &a), ("svcc", &never_built)]);
    let result = workspace_search(
        &OpenedWorkspace::from_registry(&workspace, devmap_query::Freshness::GenerationOnly),
        "Run",
        4000,
        false,
    )
    .unwrap();

    assert_eq!(result.repos_queried, 1);
    assert_eq!(result.unavailable.len(), 1, "{:?}", result.unavailable);
    assert_eq!(result.unavailable[0].repo, "svcc");
    assert!(
        result.unavailable[0].reason.contains("no store"),
        "the reason must say what was wrong: {}",
        result.unavailable[0].reason
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The one cross-repository relation this asserts, and the evidence for it.
#[test]
fn an_import_of_another_repos_go_module_is_a_link_candidate() {
    let base = scratch("links");
    let a = base.join("svc-a");
    let b = base.join("lib-b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("go.mod"), "module example.com/svca\n\ngo 1.21\n").unwrap();
    std::fs::write(b.join("go.mod"), "module example.com/libb\n\ngo 1.21\n").unwrap();
    build_repo(
        &a,
        &[(
            "main.go",
            "package main\n\nimport (\n\t\"example.com/libb/store\"\n)\n\nfunc main() {\n\t_ = store.Open(\"x\")\n}\n",
        )],
    );
    build_repo(
        &b,
        &[(
            "store/store.go",
            "package store\n\nfunc Open(p string) error {\n\treturn nil\n}\n",
        )],
    );

    let workspace = registry(&[("svca", &a), ("libb", &b)]);
    let links = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .unwrap()
    .links;

    let link = links
        .iter()
        .find(|l| l.from_repo == "svca" && l.to_repo == "libb")
        .unwrap_or_else(|| panic!("no cross-repo link found: {links:?}"));
    assert_eq!(link.module_specifier, "example.com/libb/store");
    assert!(
        link.evidence.contains("module example.com/libb"),
        "the evidence must name what matched: {}",
        link.evidence
    );

    // A repository importing its own module is not a cross-repository link.
    assert!(
        !links.iter().any(|l| l.from_repo == l.to_repo),
        "a repository was linked to itself: {links:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A Python module loaded by file path names a file beside its loader. It is
/// not a module another repository provides, even when that repository has a
/// package whose name is the path's first directory.
#[test]
fn a_python_path_load_is_not_a_cross_repo_link() {
    let base = scratch("pathload");
    let a = base.join("svc-a");
    let b = base.join("lib-b");
    build_repo(
        &a,
        &[
            (
                "run.py",
                "import importlib.util\n\
                 spec = importlib.util.spec_from_file_location(\"x\", \"scripts/x.py\")\n\
                 mod = importlib.util.module_from_spec(spec)\n",
            ),
            ("scripts/x.py", "def go():\n    pass\n"),
        ],
    );
    build_repo(&b, &[("scripts/__init__.py", "")]);

    let workspace = registry(&[("svca", &a), ("libb", &b)]);
    let links = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .unwrap()
    .links;
    assert!(
        links.is_empty(),
        "a path load was reported as a cross-repo link: {links:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// Symbol names shared between repositories must not become links. Two repos
/// both declaring `New` is the normal case, not a dependency.
#[test]
fn shared_symbol_names_alone_do_not_make_a_link() {
    let base = scratch("nolink");
    let a = base.join("svc-a");
    let b = base.join("lib-b");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(&b).unwrap();
    std::fs::write(a.join("go.mod"), "module example.com/svca\n\ngo 1.21\n").unwrap();
    std::fs::write(b.join("go.mod"), "module example.com/libb\n\ngo 1.21\n").unwrap();
    build_repo(
        &a,
        &[(
            "a.go",
            "package main\n\nfunc New() error {\n\treturn nil\n}\n",
        )],
    );
    build_repo(
        &b,
        &[(
            "b.go",
            "package store\n\nfunc New() error {\n\treturn nil\n}\n",
        )],
    );

    let workspace = registry(&[("svca", &a), ("libb", &b)]);
    let links = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .unwrap()
    .links;
    assert!(
        links.is_empty(),
        "a shared symbol name was reported as a cross-repo link: {links:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A host that dispatches a sibling repository's kernel by name — ojas and
/// qd-metal with tessl's — is a cross-repository candidate naming both ends.
/// A string matching a shader helper is not, a name two libraries declare is
/// not, and a host's own kernel stays inside its own graph.
#[test]
fn a_kernel_name_another_repo_declares_is_a_link_candidate() {
    use devmap_query::workspace::LinkKind;
    let base = scratch("kernels");
    let kernels = base.join("tessl");
    let host = base.join("ojas");
    let other = base.join("mlx");
    build_repo(
        &kernels,
        &[(
            "kernels/rows.metal",
            "inline float twice(float x) { return x * 2.0f; }\n\
             kernel void shared_name(device float *o [[buffer(0)]]) { o[0] = 0.0f; }\n\
             #define ROWS(NAME, D) kernel void NAME(device float *o [[buffer(0)]]) { o[0] = twice(D); }\n\
             ROWS(rows_h256, 256.0f)\n",
        )],
    );
    build_repo(
        &other,
        &[(
            "kernels/other.metal",
            "kernel void shared_name(device float *o [[buffer(0)]]) { o[0] = 1.0f; }\n",
        )],
    );
    build_repo(
        &host,
        &[
            (
                "src/gpu.rs",
                "const ROWS: &str = \"rows_h256\";\n\
                 pub fn attn(rt: &Runtime) { let p = rt.pipeline(ROWS); }\n\
                 pub fn own(rt: &Runtime) { let p = rt.pipeline(\"host_own\"); }\n\
                 pub fn helper(rt: &Runtime) { let p = rt.pipeline(\"twice\"); }\n\
                 pub fn ambiguous(rt: &Runtime) { let p = rt.pipeline(\"shared_name\"); }\n",
            ),
            (
                "kernels/own.metal",
                "kernel void host_own(device float *o [[buffer(0)]]) { o[0] = 2.0f; }\n",
            ),
        ],
    );

    let workspace = registry(&[("tessl", &kernels), ("ojas", &host), ("mlx", &other)]);
    let links: Vec<_> = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .unwrap()
    .links
    .into_iter()
    .filter(|link| link.kind == LinkKind::EntryName)
    .collect();
    assert_eq!(links.len(), 1, "{links:?}");
    let link = &links[0];
    assert_eq!(link.from_repo, "ojas");
    assert_eq!(link.to_repo, "tessl");
    assert_eq!(link.module_specifier, "rows_h256");
    assert_eq!(link.from_symbol.as_deref(), Some("src/gpu.rs::ROWS"));
    assert_eq!(
        link.to_symbol.as_deref(),
        Some("kernels/rows.metal::rows_h256")
    );
    assert!(
        link.evidence.contains("kernels/rows.metal"),
        "{}",
        link.evidence
    );

    // An import candidate written before kinds existed still reads as one.
    let legacy: devmap_query::workspace::LinkCandidate = serde_json::from_value(serde_json::json!({
        "from_repo": "a", "from_file": "f", "module_specifier": "m", "to_repo": "b", "evidence": "e"
    }))
    .unwrap();
    assert_eq!(legacy.kind, LinkKind::Import);
    let _ = std::fs::remove_dir_all(&base);
}

/// What `link_candidates` could not examine is part of its answer.
///
/// A repository with no store, and a provider whose `go.mod` names no module,
/// were each an `if let Ok` / `let .. else continue` that dropped the error:
/// the first contributed no imports and the second provided no module, and
/// the answer read exactly like a workspace with no links between them.
#[test]
fn link_candidates_record_what_they_could_not_examine() {
    let base = scratch("link-gaps");
    let built = base.join("built");
    let unbuilt = base.join("unbuilt");
    build_repo(&built, &[("main.py", "def main():\n    return 1\n")]);
    std::fs::create_dir_all(&unbuilt).unwrap();
    std::fs::write(unbuilt.join("go.mod"), "go 1.22\n").unwrap();

    let workspace = registry(&[("built", &built), ("unbuilt", &unbuilt)]);
    let answer = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .unwrap();
    let gaps: Vec<(&str, &str)> = answer
        .coverage_gaps
        .iter()
        .map(|gap| (gap.repo.as_str(), gap.reason.as_str()))
        .collect();
    assert!(
        gaps.iter()
            .any(|(repo, reason)| *repo == "unbuilt" && reason.starts_with("no store at")),
        "a repository whose store is missing is a gap, not an empty repository: {gaps:?}"
    );
    assert!(
        gaps.iter().any(|(repo, reason)| *repo == "unbuilt"
            && reason.contains("go.mod")
            && reason.contains("could not be parsed")),
        "a go.mod that names no module is a gap in what the provider declares: {gaps:?}"
    );
    assert!(
        gaps.iter().all(|(repo, _)| *repo != "built"),
        "a repository read in full contributes no gap: {gaps:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A store that exists but will not open is a failing `link_candidates` input
/// of its own: the `Err` arm, beside the missing-store arm above. Its imports
/// were never examined, and the answer must say so rather than read like a
/// repository that imports nothing.
#[test]
fn a_store_that_will_not_open_is_a_link_candidates_gap() {
    let base = scratch("link-corrupt-store");
    let built = base.join("built");
    let corrupt = base.join("corrupt");
    build_repo(&built, &[("main.py", "def main():\n    return 1\n")]);
    let db = devmap_extract::paths::store_path(&corrupt);
    std::fs::create_dir_all(db.parent().unwrap()).unwrap();
    std::fs::write(&db, b"this is not an SQLite database, and never was\n").unwrap();

    let workspace = registry(&[("built", &built), ("corrupt", &corrupt)]);
    let answer = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .expect("one unreadable store is a gap in the answer, not a failed answer");
    let gaps: Vec<(&str, &str)> = answer
        .coverage_gaps
        .iter()
        .map(|gap| (gap.repo.as_str(), gap.reason.as_str()))
        .collect();
    assert!(
        gaps.iter().any(|(repo, reason)| *repo == "corrupt"
            && reason.contains("could not be opened")
            && reason.contains("none of its imports were examined")),
        "a store that will not open is a gap: {gaps:?}"
    );
    assert!(
        gaps.iter().all(|(repo, _)| *repo != "built"),
        "a repository read in full contributes no gap: {gaps:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A store that opens but whose stored extractions cannot be decoded is the
/// third failing `link_candidates` input, beside the missing store and the
/// store that will not open. `latest_extractions()?` turned it into a failed
/// answer for the whole workspace: every healthy repository's links were lost
/// to one damaged payload. The damaged repository is a gap; the rest answer.
#[test]
fn a_store_whose_extractions_will_not_decode_is_a_link_candidates_gap() {
    let base = scratch("link-bad-payload");
    let built = base.join("built");
    let provider = base.join("provider");
    let damaged = base.join("damaged");
    // A real cross-repo import between the two healthy repositories, so the
    // answer has a link to lose.
    std::fs::create_dir_all(&built).unwrap();
    std::fs::create_dir_all(&provider).unwrap();
    std::fs::write(
        built.join("go.mod"),
        "module example.com/built\n\ngo 1.21\n",
    )
    .unwrap();
    std::fs::write(
        provider.join("go.mod"),
        "module example.com/provider\n\ngo 1.21\n",
    )
    .unwrap();
    build_repo(
        &built,
        &[(
            "main.go",
            "package main\n\nimport (\n\t\"example.com/provider/store\"\n)\n\nfunc main() {\n\t_ = store.Open(\"x\")\n}\n",
        )],
    );
    build_repo(
        &provider,
        &[(
            "store/store.go",
            "package store\n\nfunc Open(p string) error {\n\treturn nil\n}\n",
        )],
    );
    build_repo(&damaged, &[("lib.py", "def lib():\n    return 2\n")]);
    let db = devmap_extract::paths::store_path(&damaged);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let changed = conn
            .execute(
                "UPDATE file_payloads SET extraction_json = 'not an extraction'",
                [],
            )
            .unwrap();
        assert!(changed > 0, "the fixture has a payload to damage");
    }

    let workspace = registry(&[
        ("built", &built),
        ("provider", &provider),
        ("damaged", &damaged),
    ]);
    let answer = link_candidates(&OpenedWorkspace::from_registry(
        &workspace,
        devmap_query::Freshness::GenerationOnly,
    ))
    .expect("one undecodable store is a gap in the answer, not a failed answer");
    assert!(
        answer
            .links
            .iter()
            .any(|l| l.from_repo == "built" && l.to_repo == "provider"),
        "the healthy repositories keep their link: {:?}",
        answer.links
    );
    let gaps: Vec<(&str, &str)> = answer
        .coverage_gaps
        .iter()
        .map(|gap| (gap.repo.as_str(), gap.reason.as_str()))
        .collect();
    assert!(
        gaps.iter().any(|(repo, reason)| *repo == "damaged"
            && reason.contains("could not be read")
            && reason.contains("none of its imports were examined")),
        "a store whose extractions will not decode is a gap: {gaps:?}"
    );
    assert!(
        gaps.iter()
            .all(|(repo, _)| *repo != "built" && *repo != "provider"),
        "a repository read in full contributes no gap: {gaps:?}"
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// A store that opens but whose search query fails (damaged payload/analysis)
/// must be recorded in `unavailable` rather than aborting the whole federated
/// search via `?` and discarding every healthy repository's hits.
#[test]
fn a_store_whose_search_fails_is_recorded_in_unavailable_not_aborting_healthy_repos() {
    let base = scratch("search-damaged");
    let healthy = base.join("healthy");
    let damaged = base.join("damaged");
    build_repo(
        &healthy,
        &[(
            "main.go",
            "package main\n\nfunc RunHealthy() error {\n\treturn nil\n}\n",
        )],
    );
    build_repo(
        &damaged,
        &[(
            "lib.go",
            "package lib\n\nfunc RunDamaged() error {\n\treturn nil\n}\n",
        )],
    );
    let db = devmap_extract::paths::store_path(&damaged);
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let changed = conn
            .execute("UPDATE generations SET analysis_json = 'not json'", [])
            .unwrap();
        assert!(changed > 0, "the fixture has a generation row to damage");
    }

    let workspace = registry(&[("healthy", &healthy), ("damaged", &damaged)]);
    for semantic in [false, true] {
        let answer = workspace_search(
            &OpenedWorkspace::from_registry(&workspace, devmap_query::Freshness::GenerationOnly),
            "Run",
            4000,
            semantic,
        )
        .expect("one failing store search must not abort the federated workspace search");
        assert_eq!(answer.repos_queried, 1, "semantic={semantic}");
        assert!(
            answer.items.iter().any(|item| item.repo == "healthy"),
            "healthy repository hits must survive (semantic={semantic}): {:?}",
            answer.items
        );
        assert!(
            answer
                .unavailable
                .iter()
                .any(|gap| gap.repo == "damaged" && !gap.reason.is_empty()),
            "damaged repository must appear in unavailable (semantic={semantic}): {:?}",
            answer.unavailable
        );
        assert!(
            answer.unavailable.iter().all(|gap| gap.repo != "healthy"),
            "healthy repository must not appear in unavailable: {:?}",
            answer.unavailable
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cli_federate_clones_and_dead_emit_json_and_human_output() {
    let base = scratch("cli-federate-clones-dead");
    let lib = base.join("lib-repo");
    let app = base.join("app-repo");

    let shared_body = r#"export function sharedClone(nums: number[], scale: number): number {
    let acc = 0;
    for (let i = 0; i < nums.length; i++) {
        if (nums[i] > 0) {
            acc += nums[i] * scale + 1;
        }
    }
    return acc;
}
"#;
    build_repo(
        &lib,
        &[
            (
                "package.json",
                r#"{"name": "@cli/lib", "main": "./src/billing.ts"}"#,
            ),
            (
                "src/billing.ts",
                &format!(
                    "{shared_body}\n\
                     export function usedByApp(): number {{ return 1; }}\n\
                     export function unusedExport(): number {{ return 2; }}\n"
                ),
            ),
        ],
    );
    build_repo(
        &app,
        &[
            ("package.json", r#"{"name": "@cli/app"}"#),
            (
                "main.ts",
                &format!(
                    "import {{ usedByApp }} from '@cli/lib';\n\
                     {shared_body}\n\
                     function run(): number {{ return usedByApp() + sharedClone([1, 2], 3); }}\n\
                     run();\n"
                ),
            ),
        ],
    );

    let ws_path = base.join("workspace.json");
    std::fs::write(
        &ws_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "repos": [
                {"name": "lib-repo", "root": lib},
                {"name": "app-repo", "root": app},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_devmap");

    // 1. `devmap federate clones --json --cross-repo-only`
    let clones_json = std::process::Command::new(bin)
        .args([
            "--json",
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--cross-repo-only",
        ])
        .output()
        .expect("run devmap federate clones --json");
    assert!(
        clones_json.status.success(),
        "clones --json failed: {}",
        String::from_utf8_lossy(&clones_json.stderr)
    );
    let parsed_clones: serde_json::Value =
        serde_json::from_slice(&clones_json.stdout).expect("valid clones json");
    assert_eq!(parsed_clones["repos_queried"], serde_json::json!(2));
    assert!(
        parsed_clones["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["cross_repo"] == serde_json::json!(true)),
        "expected cross-repo clone group: {parsed_clones}"
    );

    // 2. `devmap federate clones` human-readable
    let clones_human = std::process::Command::new(bin)
        .args([
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--cross-repo-only",
        ])
        .output()
        .expect("run devmap federate clones");
    assert!(clones_human.status.success());
    let human_stdout = String::from_utf8_lossy(&clones_human.stdout);
    assert!(
        human_stdout.contains("repos_queried=2/2") && human_stdout.contains("sharedClone"),
        "unexpected human clones output: {human_stdout}"
    );

    // 3. `devmap federate dead --json --source-repo lib-repo`
    let dead_json = std::process::Command::new(bin)
        .args([
            "--json",
            "federate",
            "dead",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--source-repo",
            "lib-repo",
        ])
        .output()
        .expect("run devmap federate dead --json");
    assert!(
        dead_json.status.success(),
        "dead --json failed: {}",
        String::from_utf8_lossy(&dead_json.stderr)
    );
    let parsed_dead: serde_json::Value =
        serde_json::from_slice(&dead_json.stdout).expect("valid dead json");
    assert_eq!(parsed_dead["coverage_complete"], serde_json::json!(true));
    assert!(
        parsed_dead["unused_exports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol_name"]
                .as_str()
                .unwrap_or_default()
                .ends_with("unusedExport")
                && s["confirmed_dead"] == serde_json::json!(true)),
        "expected confirmed_dead unusedExport: {parsed_dead}"
    );
    assert!(
        parsed_dead["active_exports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["symbol_name"]
                .as_str()
                .unwrap_or_default()
                .ends_with("usedByApp")),
        "expected active usedByApp: {parsed_dead}"
    );

    // 4. `devmap federate dead` human-readable
    let dead_human = std::process::Command::new(bin)
        .args([
            "federate",
            "dead",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--source-repo",
            "lib-repo",
        ])
        .output()
        .expect("run devmap federate dead");
    assert!(dead_human.status.success());
    let dead_stdout = String::from_utf8_lossy(&dead_human.stdout);
    assert!(
        dead_stdout.contains("coverage_complete=true") && dead_stdout.contains("unusedExport"),
        "unexpected human dead output: {dead_stdout}"
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cli_workspace_sync_and_check_freshness_flags() {
    use std::process::Command;

    let base = scratch("cli-sync-freshness");
    let lib_repo = base.join("lib-b");
    let svc_repo = base.join("svc-a");
    build_repo(
        &lib_repo,
        &[
            ("go.mod", "module example.com/libb\n\ngo 1.22\n"),
            (
                "lib.go",
                "package libb\n\nfunc ExportedOp() int { return 1 }\n",
            ),
        ],
    );
    build_repo(
        &svc_repo,
        &[
            ("go.mod", "module example.com/svca\n\ngo 1.22\n"),
            (
                "main.go",
                "package main\n\nimport \"example.com/libb\"\n\nfunc Main() int { return libb.ExportedOp() }\n",
            ),
        ],
    );

    let manifest = base.join("workspace.json");
    std::fs::write(
        &manifest,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "repos": [
                {"name": "libb", "root": lib_repo},
                {"name": "svca", "root": svc_repo},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let run_cli = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_devmap"))
            .arg("--root")
            .arg(&base)
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "devmap {args:?} failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };

    // 1. `devmap workspace sync --workspace <manifest>` builds `.devmap/workspace_index.sqlite`
    let sync1 = run_cli(&[
        "workspace",
        "sync",
        "--workspace",
        manifest.to_str().unwrap(),
    ]);
    assert_eq!(sync1["repos_total"], 2, "{sync1:#}");
    assert_eq!(sync1["repos_synced"], 2, "{sync1:#}");
    assert_eq!(sync1["repos_unchanged"], 0, "{sync1:#}");

    // Second sync with no changes skips both repos
    let sync2 = run_cli(&[
        "workspace",
        "sync",
        "--workspace",
        manifest.to_str().unwrap(),
    ]);
    assert_eq!(sync2["repos_synced"], 0, "{sync2:#}");
    assert_eq!(sync2["repos_unchanged"], 2, "{sync2:#}");

    // 2. Edit a file on disk without rebuilding: default `federate status` and `federate impact`
    //    use `GenerationOnly` (fast, does not walk tree), while `--check-freshness` walks the tree
    //    and reports staleness.
    std::fs::write(
        svc_repo.join("main.go"),
        "package main\n\nimport \"example.com/libb\"\n\nfunc Main() int { return libb.ExportedOp() + 1 }\n",
    )
    .unwrap();

    let fast_status = run_cli(&[
        "federate",
        "status",
        "--workspace",
        manifest.to_str().unwrap(),
    ]);
    assert_eq!(
        fast_status["walk_incomplete"], false,
        "default GenerationOnly status should not walk working tree: {fast_status:#}"
    );

    let full_status = run_cli(&[
        "federate",
        "status",
        "--workspace",
        manifest.to_str().unwrap(),
        "--check-freshness",
    ]);
    assert_eq!(
        full_status["walk_incomplete"], true,
        "--check-freshness status must detect edited working tree: {full_status:#}"
    );

    let fast_impact = run_cli(&[
        "federate",
        "impact",
        "ExportedOp",
        "--workspace",
        manifest.to_str().unwrap(),
    ]);
    assert_eq!(fast_impact["walk_incomplete"], false, "{fast_impact:#}");
    assert!(
        fast_impact["hits"]
            .as_array()
            .is_some_and(|h| !h.is_empty()),
        "{fast_impact:#}"
    );

    let full_impact = run_cli(&[
        "federate",
        "impact",
        "ExportedOp",
        "--workspace",
        manifest.to_str().unwrap(),
        "--check-freshness",
    ]);
    assert_eq!(
        full_impact["walk_incomplete"], true,
        "--check-freshness impact must detect edited working tree: {full_impact:#}"
    );

    // 3. `devmap workspace list` defaults to GenerationOnly and supports `--check-freshness`
    let _ = run_cli(&[
        "workspace",
        "add",
        svc_repo.to_str().unwrap(),
        "--name",
        "svca",
    ]);
    let fast_list = run_cli(&["workspace", "list", "--allow-external-roots"]);
    assert_eq!(fast_list["repos"][0]["healthy"], true, "{fast_list:#}");
    let full_list = run_cli(&[
        "workspace",
        "list",
        "--allow-external-roots",
        "--check-freshness",
    ]);
    assert_eq!(full_list["repos"][0]["healthy"], false, "{full_list:#}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cli_federate_clones_supports_near_blocks_include_tests_and_validates_args() {
    let base = scratch("cli-federate-clones-near");
    let repo_a = base.join("repo-a");
    let repo_b = base.join("repo-b");

    let near_a = r#"export function aggregateA(items: number[], factor: number, offset: number): number {
    let sum = 0;
    let count = 0;
    let peak = 0;
    for (let i = 0; i < items.length; i++) {
        const current = items[i] * factor + offset;
        if (current > 10) {
            sum += current;
            count += 1;
            if (current > peak) {
                peak = current;
            }
        } else if (current > 0) {
            sum += current * 2;
        }
    }
    if (count === 0) {
        return 0;
    }
    return sum / count + peak;
}
"#;
    let near_b = r#"export function aggregateB(items: number[], factor: number, offset: number): number {
    let sum = 0;
    let count = 0;
    let peak = 0;
    for (let i = 0; i < items.length; i++) {
        const current = items[i] * factor + offset;
        if (current > 10) {
            sum += current;
            count += 1;
            if (current > peak) {
                peak = current;
            }
        } else if (current > 0) {
            sum += current * 2;
            count += 0;
        }
    }
    if (count === 0) {
        return 0;
    }
    return sum / count + peak;
}
"#;
    let shared_loop = r#"    for (let idx = 0; idx < records.length; idx++) {
        const entry = records[idx] * 2 + 1;
        if (entry > 25) {
            acc += entry * 3 - 2;
            hits += 1;
            if (entry > maxSeen) {
                maxSeen = entry;
            }
        } else if (entry < -15) {
            acc -= entry * 2 + 1;
            misses += 1;
        } else if (entry > 0) {
            acc += entry + 4;
        } else {
            acc -= 1;
        }
    }"#;
    let block_a = format!(
        "export function runAlpha(records: number[]): number {{\n\
         let acc = 10;\n\
         let hits = 0;\n\
         let misses = 0;\n\
         let maxSeen = 0;\n\
         {shared_loop}\n\
         return acc + hits - misses + maxSeen + 1;\n\
         }}\n"
    );
    let block_b = format!(
        "export function runBeta(records: number[], tag: string): string {{\n\
         let acc = 0;\n\
         let hits = 0;\n\
         let misses = 0;\n\
         let maxSeen = 0;\n\
         const prefix = tag.trim();\n\
         {shared_loop}\n\
         return prefix + ':' + String(acc * 2 + hits + misses + maxSeen);\n\
         }}\n"
    );
    let test_dup = r#"export function testHelper(items: number[]): number {
    let acc = 0;
    for (let i = 0; i < items.length; i++) {
        if (items[i] % 2 === 0) {
            acc += items[i] * 7 + 3;
        } else {
            acc -= items[i] * 5;
        }
    }
    return acc;
}
"#;

    build_repo(
        &repo_a,
        &[
            ("src/core.ts", &format!("{near_a}\n{block_a}\n")),
            ("tests/helper.test.ts", test_dup),
        ],
    );
    build_repo(
        &repo_b,
        &[
            ("src/core.ts", &format!("{near_b}\n{block_b}\n")),
            ("tests/helper.test.ts", test_dup),
        ],
    );

    let ws_path = base.join("workspace.json");
    std::fs::write(
        &ws_path,
        serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "repos": [
                {"name": "repo-a", "root": repo_a},
                {"name": "repo-b", "root": repo_b},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_devmap");

    // 1. `--kind near --cross-repo-only` returns real near-clone group with similarity.
    let near_out = std::process::Command::new(bin)
        .args([
            "--json",
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--kind",
            "near",
            "--cross-repo-only",
        ])
        .output()
        .expect("run federate clones --kind near");
    assert!(
        near_out.status.success(),
        "near clones failed: {}",
        String::from_utf8_lossy(&near_out.stderr)
    );
    let near_json: serde_json::Value = serde_json::from_slice(&near_out.stdout).unwrap();
    assert!(
        near_json["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["kind"] == "Near"
                && g["cross_repo"] == true
                && g["repo_count"] == 2
                && g["similarity"].as_f64().is_some_and(|s| s >= 0.80)),
        "expected cross-repo near group: {near_json:#}"
    );

    // 2. `--granularity blocks --cross-repo-only` returns cross-repo block clones.
    let blocks_out = std::process::Command::new(bin)
        .args([
            "--json",
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--granularity",
            "blocks",
            "--cross-repo-only",
        ])
        .output()
        .expect("run federate clones --granularity blocks");
    assert!(blocks_out.status.success());
    let blocks_json: serde_json::Value = serde_json::from_slice(&blocks_out.stdout).unwrap();
    assert!(
        blocks_json["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["is_block"] == true
                && g["cross_repo"] == true
                && g["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|m| m["is_block"] == true && m["block_kind"].is_string())),
        "expected cross-repo block group: {blocks_json:#}"
    );

    // 3. Test paths excluded by default and included with `--include-tests`.
    let default_out = std::process::Command::new(bin)
        .args([
            "--json",
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--cross-repo-only",
        ])
        .output()
        .expect("run federate clones default");
    assert!(default_out.status.success());
    let default_json: serde_json::Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert!(default_json["groups"]
        .as_array()
        .unwrap()
        .iter()
        .all(|g| g["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["symbol_name"] != "testHelper")));

    let include_tests_out = std::process::Command::new(bin)
        .args([
            "--json",
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--cross-repo-only",
            "--include-tests",
        ])
        .output()
        .expect("run federate clones --include-tests");
    assert!(include_tests_out.status.success());
    let include_tests_json: serde_json::Value =
        serde_json::from_slice(&include_tests_out.stdout).unwrap();
    assert!(include_tests_json["groups"]
        .as_array()
        .unwrap()
        .iter()
        .any(|g| g["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["symbol_name"] == "testHelper")));

    // 4. Invalid --kind, --granularity, and --min-similarity are rejected.
    for bad_args in [
        vec![
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--kind",
            "bogus",
        ],
        vec![
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--granularity",
            "lines",
        ],
        vec![
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--min-similarity",
            "0.0",
        ],
        vec![
            "federate",
            "clones",
            "--workspace",
            ws_path.to_str().unwrap(),
            "--min-similarity",
            "1.5",
        ],
    ] {
        let out = std::process::Command::new(bin)
            .args(&bad_args)
            .output()
            .expect("run invalid federate clones");
        assert!(
            !out.status.success(),
            "expected failure for {bad_args:?}, got stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}
