//! Cross-language seam resolution tests: process invocations, embedded assets,
//! HTTP route-to-client matching, abstention on ambiguity, determinism, and
//! preservation of normal single-language isolation.

use devmap_extract::model::{Confidence, EdgeKind};
use devmap_extract::{extract_file, AssetBundleMapping, ProjectManifests, WorkspaceBinary};
use devmap_resolve::model::{Resolution, ResolutionLimits};
use devmap_resolve::resolver::{ResolutionStateSnapshot, Resolver};

fn resolve_with_manifests(
    extractions: &[devmap_extract::model::Extraction],
    manifests: &ProjectManifests,
) -> Vec<devmap_resolve::model::ResolvedEdge> {
    let mut resolver = Resolver::new();
    resolver.index_project_manifests(manifests);
    resolver.index_extractions(extractions);
    resolver.resolve_all(extractions).unwrap().edges
}

#[test]
fn go_to_rust_process_seams_resolve_direct_const_and_package_hints_and_abstain_on_noise() {
    let go_client = extract_file(
        "backend/dc/dcverify/dcverify.go",
        r#"package dcverify
import (
    "context"
    "os/exec"
)
const identity = "dc-verify"

type Client struct { Binary string }

func (c *Client) Run(ctx context.Context) {
    _ = exec.CommandContext(ctx, c.Binary, "check")
}
"#,
    );
    let go_direct = extract_file(
        "backend/dc/runner/run.go",
        r#"package runner
import "os/exec"
func Spawn() {
    _ = exec.Command("devmap", "build")
    _ = exec.Command("unknown-binary", "arg")
}
"#,
    );
    // Generic shell runner in a package that also calls ResolveComponent("dcverify")
    // must abstain because `shell` is not a canonical binary-path expression.
    let go_verify_rigor = extract_file(
        "backend/verify/rigor.go",
        r#"package verify
func initClient(root string) {
    _, _ = proc.ResolveComponent("dcverify", root, nil)
}
"#,
    );
    let go_verify_cmd = extract_file(
        "backend/verify/commands.go",
        r#"package verify
import (
    "context"
    "os/exec"
)
func runCommand(ctx context.Context, shell string) {
    _ = exec.CommandContext(ctx, shell, "-c", "true")
}
"#,
    );
    let rust_verify = extract_file("rust/dc-verify/src/bin/dcverify.rs", "fn main() {}\n");
    let rust_devmap = extract_file("rust/devmap-cli/src/main.rs", "fn main() {}\n");

    let manifests = ProjectManifests {
        workspace_binaries: vec![
            WorkspaceBinary {
                name: "dcverify".into(),
                root_file: "rust/dc-verify/src/bin/dcverify.rs".into(),
                ecosystem: "cargo".into(),
            },
            WorkspaceBinary {
                name: "dc-verify".into(),
                root_file: "rust/dc-verify/src/bin/dcverify.rs".into(),
                ecosystem: "cargo".into(),
            },
            WorkspaceBinary {
                name: "devmap".into(),
                root_file: "rust/devmap-cli/src/main.rs".into(),
                ecosystem: "cargo".into(),
            },
        ],
        ..Default::default()
    };

    let extractions = vec![
        go_client,
        go_direct,
        go_verify_rigor,
        go_verify_cmd,
        rust_verify,
        rust_devmap,
    ];
    let edges = resolve_with_manifests(&extractions, &manifests);
    let wired: Vec<_> = edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::WiredTo)
        .collect();

    assert!(
        wired.iter().any(|e| {
            e.source_file == "backend/dc/dcverify/dcverify.go"
                && e.target_file == "rust/dc-verify/src/bin/dcverify.rs"
                && matches!(
                    e.resolution.as_deref(),
                    Some(Resolution::UniqueNamespaced { .. })
                )
        }),
        "expected Go c.Binary -> dc-verify WiredTo edge, got {wired:?}"
    );
    assert!(
        wired.iter().any(|e| {
            e.source_file == "backend/dc/runner/run.go"
                && e.target_file == "rust/devmap-cli/src/main.rs"
        }),
        "expected Go literal 'devmap' -> devmap-cli WiredTo edge, got {wired:?}"
    );
    assert!(
        !wired
            .iter()
            .any(|e| e.source_file == "backend/verify/commands.go"),
        "arbitrary shell variable must abstain, got {wired:?}"
    );

    // Reversing extraction order must produce identical sorted WiredTo edges.
    let mut reversed = extractions;
    reversed.reverse();
    let rev_edges = resolve_with_manifests(&reversed, &manifests);
    let rev_wired: Vec<_> = rev_edges
        .iter()
        .filter(|e| e.edge_kind == EdgeKind::WiredTo)
        .collect();
    assert_eq!(wired.len(), rev_wired.len());
    for (a, b) in wired.iter().zip(rev_wired.iter()) {
        assert_eq!(
            (
                &a.source_file,
                &a.target_file,
                &a.source_symbol,
                &a.target_symbol
            ),
            (
                &b.source_file,
                &b.target_file,
                &b.source_symbol,
                &b.target_symbol
            ),
        );
    }
}

fn cargo_binary(name: &str, root_file: &str) -> WorkspaceBinary {
    WorkspaceBinary {
        name: name.into(),
        root_file: root_file.into(),
        ecosystem: "cargo".into(),
    }
}

/// Resolve from scratch and as a one-file edit over a stored state, and require
/// the `WiredTo` edges to agree. `edited` is the file the delta changes.
fn wired_edges_by_both_paths(
    extractions: &[devmap_extract::model::Extraction],
    manifests: &ProjectManifests,
    edited: &str,
) -> Vec<devmap_resolve::model::ResolvedEdge> {
    let wired = |edges: Vec<devmap_resolve::model::ResolvedEdge>| {
        edges
            .into_iter()
            .filter(|e| e.edge_kind == EdgeKind::WiredTo)
            .collect::<Vec<_>>()
    };
    let limits = ResolutionLimits::default();
    let full = wired(resolve_with_manifests(extractions, manifests));

    // The stored state is one in which the edited file held nothing.
    let mut before = extractions.to_vec();
    let slot = before.iter_mut().find(|e| e.file_path == edited).unwrap();
    *slot = extract_file(edited, "package empty\n");
    let mut old_resolver = Resolver::new();
    old_resolver.index_project_manifests(manifests);
    old_resolver.index_extractions(&before);
    let first = old_resolver
        .resolve_all_with_limits_reusing(&before, limits, Default::default())
        .unwrap();
    let mut state = ResolutionStateSnapshot::from_full_resolve(
        &before,
        first.result.edges,
        first.result.unresolved,
        first.file_index_deps,
        first.budget,
    );

    let mut resolver = Resolver::new();
    resolver.index_project_manifests(manifests);
    resolver.index_extractions(extractions);
    let changed: Vec<_> = extractions
        .iter()
        .filter(|e| e.file_path == edited)
        .cloned()
        .collect();
    resolver
        .resolve_delta_with_limits(&changed, &[], &[], &mut state, limits)
        .unwrap();
    let delta = wired(state.into_resolution_result(&resolver).edges);
    assert_eq!(
        serde_json::to_string(&full).unwrap(),
        serde_json::to_string(&delta).unwrap(),
        "full and delta builds disagree"
    );
    full
}

/// Two names for one binary (a crate's package name and its bin name) are one
/// target, so the package resolves as if it had named it once.
#[test]
fn two_names_for_one_binary_resolve_to_one_edge() {
    let extractions = [
        extract_file(
            "backend/dc/dcverify/dcverify.go",
            "package dcverify\nimport \"os/exec\"\ntype Client struct { Binary string }\nfunc (c *Client) Run() { _ = exec.Command(c.Binary, \"check\") }\n",
        ),
        extract_file(
            "backend/dc/dcverify/wire_gen.go",
            "package dcverify\nconst (\n\tcomponentID = \"dcverify\"\n\tidentity = \"dc-verify\"\n)\n",
        ),
        extract_file("rust/dc-verify/src/bin/dcverify.rs", "fn main() {}\n"),
    ];
    assert_eq!(extractions[1].go_binary_hints.len(), 2);
    let root = "rust/dc-verify/src/bin/dcverify.rs";
    let manifests = ProjectManifests {
        workspace_binaries: vec![
            cargo_binary("dcverify", root),
            cargo_binary("dc-verify", root),
        ],
        ..Default::default()
    };
    let wired =
        wired_edges_by_both_paths(&extractions, &manifests, "backend/dc/dcverify/wire_gen.go");
    assert_eq!(wired.len(), 1, "{wired:?}");
    assert_eq!(wired[0].target_file, root);
    assert_eq!(
        wired[0].source_symbol,
        "backend/dc/dcverify/dcverify.go::Client.Run"
    );
    assert!(
        matches!(
            wired[0].resolution.as_deref(),
            Some(Resolution::UniqueNamespaced { .. })
        ),
        "{wired:?}"
    );
}

/// A package that names two binaries may start either one through its
/// binary-path field, so each gets a low-confidence candidate edge. Dropping
/// them would leave both binaries looking as if no Go code ran them.
#[test]
fn a_package_naming_two_binaries_gets_a_low_confidence_edge_to_each() {
    let extractions = [
        extract_file(
            "backend/dc/devmap/client.go",
            "package devmap\nimport \"os/exec\"\ntype Client struct { Binary string }\nfunc (c *Client) invoke() { _ = exec.Command(c.Binary, \"build\") }\nfunc Find() { _, _ = exec.LookPath(\"devmap\") }\n",
        ),
        extract_file(
            "backend/dc/devmap/fallback.go",
            "package devmap\nimport \"os/exec\"\nfunc FindGrep() { _, _ = exec.LookPath(\"dcgrep\") }\n",
        ),
        extract_file("rust/devmap-cli/src/main.rs", "fn main() {}\n"),
        extract_file("rust/dc-grep/src/bin/dcgrep.rs", "fn main() {}\n"),
    ];
    let manifests = ProjectManifests {
        workspace_binaries: vec![
            cargo_binary("devmap", "rust/devmap-cli/src/main.rs"),
            cargo_binary("dcgrep", "rust/dc-grep/src/bin/dcgrep.rs"),
        ],
        ..Default::default()
    };
    let wired =
        wired_edges_by_both_paths(&extractions, &manifests, "backend/dc/devmap/fallback.go");
    let invoke: Vec<_> = wired
        .iter()
        .filter(|e| e.source_symbol == "backend/dc/devmap/client.go::Client.invoke")
        .collect();
    let targets: Vec<&str> = invoke.iter().map(|e| e.target_file.as_str()).collect();
    assert_eq!(
        targets,
        [
            "rust/dc-grep/src/bin/dcgrep.rs",
            "rust/devmap-cli/src/main.rs"
        ],
        "{wired:?}"
    );
    for edge in invoke {
        assert_eq!(edge.confidence, Confidence::LOW, "{edge:?}");
        assert!(
            matches!(
                edge.resolution.as_deref(),
                Some(Resolution::Dispatch { candidates, .. }) if candidates.len() == 2
            ),
            "{edge:?}"
        );
    }
}

#[test]
fn ambiguous_workspace_binary_name_abstains() {
    let go_caller = extract_file(
        "backend/run.go",
        "package main\nimport \"os/exec\"\nfunc main() { _ = exec.Command(\"dup-bin\") }\n",
    );
    let bin_a = extract_file("rust/a/src/main.rs", "fn main() {}\n");
    let bin_b = extract_file("rust/b/src/main.rs", "fn main() {}\n");

    let manifests = ProjectManifests {
        workspace_binaries: vec![
            WorkspaceBinary {
                name: "dup-bin".into(),
                root_file: "rust/a/src/main.rs".into(),
                ecosystem: "cargo".into(),
            },
            WorkspaceBinary {
                name: "dup-bin".into(),
                root_file: "rust/b/src/main.rs".into(),
                ecosystem: "cargo".into(),
            },
        ],
        ..Default::default()
    };

    let edges = resolve_with_manifests(&[go_caller, bin_a, bin_b], &manifests);
    assert!(
        !edges.iter().any(|e| e.edge_kind == EdgeKind::WiredTo),
        "ambiguous binary name must abstain: {edges:?}"
    );
}

#[test]
fn rust_include_str_and_go_embed_link_via_bundle_mapping_and_abstain_when_ambiguous() {
    let rust_page = extract_file(
        "rust/query/src/page.rs",
        r#"const BUNDLE: &str = include_str!("../assets/code-map.js.bundle");"#,
    );
    let ts_entry = extract_file(
        "rust/query/assets/code-map/src/page/entry.ts",
        "export function boot() {}\n",
    );
    let go_embed = extract_file(
        "backend/ui/embed.go",
        "package ui\nimport _ \"embed\"\n//go:embed dist/app.js\nvar appJS string\n",
    );
    let ui_entry = extract_file("backend/ui/src/index.ts", "export const ok = true;\n");

    let manifests = ProjectManifests {
        asset_bundles: vec![
            AssetBundleMapping {
                output_path: "rust/query/assets/code-map.js.bundle".into(),
                entry_file: "rust/query/assets/code-map/src/page/entry.ts".into(),
                declared_in: "scripts/code-map-bundle.mjs".into(),
            },
            AssetBundleMapping {
                output_path: "backend/ui/dist/app.js".into(),
                entry_file: "backend/ui/src/index.ts".into(),
                declared_in: "package.json".into(),
            },
        ],
        ..Default::default()
    };

    let edges = resolve_with_manifests(
        &[rust_page.clone(), ts_entry.clone(), go_embed, ui_entry],
        &manifests,
    );
    assert!(
        edges.iter().any(|e| {
            e.edge_kind == EdgeKind::WiredTo
                && e.source_file == "rust/query/src/page.rs"
                && e.target_file == "rust/query/assets/code-map/src/page/entry.ts"
        }),
        "expected Rust include_str! -> TS entry WiredTo edge, got {edges:?}"
    );
    assert!(
        edges.iter().any(|e| {
            e.edge_kind == EdgeKind::WiredTo
                && e.source_file == "backend/ui/embed.go"
                && e.target_file == "backend/ui/src/index.ts"
        }),
        "expected Go //go:embed -> TS entry WiredTo edge, got {edges:?}"
    );

    // Ambiguous bundle output mapping (two distinct entry files) must abstain.
    let ts_entry2 = extract_file(
        "rust/query/assets/code-map/src/page/entry2.ts",
        "export function boot2() {}\n",
    );
    let ambig = ProjectManifests {
        asset_bundles: vec![
            AssetBundleMapping {
                output_path: "rust/query/assets/code-map.js.bundle".into(),
                entry_file: "rust/query/assets/code-map/src/page/entry.ts".into(),
                declared_in: "scripts/a.mjs".into(),
            },
            AssetBundleMapping {
                output_path: "rust/query/assets/code-map.js.bundle".into(),
                entry_file: "rust/query/assets/code-map/src/page/entry2.ts".into(),
                declared_in: "scripts/b.mjs".into(),
            },
        ],
        ..Default::default()
    };
    let ambig_edges = resolve_with_manifests(&[rust_page, ts_entry, ts_entry2], &ambig);
    assert!(
        !ambig_edges.iter().any(|e| e.edge_kind == EdgeKind::WiredTo),
        "ambiguous asset bundle output must abstain: {ambig_edges:?}"
    );
}

#[test]
fn http_client_calls_resolve_unique_route_and_abstain_on_ambiguous_routes() {
    let server = extract_file(
        "backend/routes.py",
        r#"from fastapi import FastAPI
app = FastAPI()

@app.get("/api/users/{user_id}")
def get_user(user_id: int):
    return {}
"#,
    );
    let client = extract_file(
        "frontend/api.ts",
        r#"export function fetchUser(id: string) {
    return fetch(`/api/users/${id}`);
}
"#,
    );
    let edges = resolve_with_manifests(
        &[server.clone(), client.clone()],
        &ProjectManifests::default(),
    );
    assert!(
        edges.iter().any(|e| {
            e.edge_kind == EdgeKind::WiredTo
                && e.source_file == "frontend/api.ts"
                && e.target_file == "backend/routes.py"
        }),
        "expected TS fetch -> FastAPI route WiredTo edge, got {edges:?}"
    );

    // Adding a second route matching the same pattern+verb must abstain.
    let server2 = extract_file(
        "backend/routes_v2.py",
        r#"from fastapi import FastAPI
app = FastAPI()

@app.get("/api/users/{id}")
def get_user_v2(id: int):
    return {}
"#,
    );
    let ambig_edges =
        resolve_with_manifests(&[server, server2, client], &ProjectManifests::default());
    assert!(
        !ambig_edges.iter().any(|e| e.edge_kind == EdgeKind::WiredTo),
        "ambiguous HTTP route match must abstain: {ambig_edges:?}"
    );
}

/// A secret file's call URL is stored as a marker whose `<...>` form reads as a
/// route parameter, so it must be skipped rather than matched.
#[test]
fn a_secret_files_withheld_http_call_never_wires_to_a_route() {
    let server = extract_file(
        "backend/routes.py",
        r#"from fastapi import FastAPI
app = FastAPI()

@app.get("/health")
def health():
    return {}
"#,
    );
    let source = r#"export function ping() {
    return fetch('/health');
}
"#;
    for (path, wired) in [("frontend/client.ts", true), ("secrets/client.ts", false)] {
        let client = extract_file(path, source);
        assert_eq!(client.http_client_calls.len(), 1, "{path}");
        let edges = resolve_with_manifests(&[server.clone(), client], &ProjectManifests::default());
        assert_eq!(
            edges
                .iter()
                .any(|e| e.edge_kind == EdgeKind::WiredTo && e.source_file == path),
            wired,
            "{path}: {edges:?}"
        );
    }
}
