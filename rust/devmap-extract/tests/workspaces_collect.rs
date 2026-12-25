//! npm / yarn / bun / pnpm workspaces are collected beside source, and what could not
//! be turned into a mapping is a recorded gap, never silence.

use std::fs;

use devmap_extract::collect_project_manifests;
use devmap_extract::model::DiscoverySkipReason;

fn tree(files: &[(&str, &str)]) -> tempdir_lite::Dir {
    let dir = tempdir_lite::Dir::new();
    for (path, body) in files {
        let full = dir.path().join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, body).unwrap();
    }
    dir
}

/// A scratch directory without a new dependency.
mod tempdir_lite {
    use std::path::{Path, PathBuf};

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new() -> Self {
            // A counter, not the clock alone: tests of one binary run in
            // parallel and two can read the same nanosecond.
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let unique = format!(
                "devmap-workspaces-{}-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let path = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }
        pub fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.0).ok();
        }
    }
}

fn reasons(manifests: &devmap_extract::ProjectManifests, path: &str) -> Vec<String> {
    manifests
        .refusals
        .iter()
        .filter(|(refused, _)| refused == path)
        .filter_map(|(_, why)| match why {
            DiscoverySkipReason::Unreadable { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn members_are_linked_by_name_to_their_directory() {
    let dir = tree(&[
        (
            "package.json",
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        ),
        (
            "packages/shared/package.json",
            r#"{"name":"@acme/shared","main":"src/index.ts"}"#,
        ),
    ]);
    let manifests = collect_project_manifests(dir.path()).unwrap();
    assert_eq!(manifests.ts_workspaces.len(), 1);
    assert_eq!(manifests.ts_workspaces[0].name, "@acme/shared");
    assert_eq!(manifests.ts_workspaces[0].dir, "packages/shared");
    assert!(manifests.refusals.is_empty(), "{:?}", manifests.refusals);
}

#[test]
fn a_package_json_that_does_not_parse_is_a_coverage_gap_not_silence() {
    let dir = tree(&[
        (
            "package.json",
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        ),
        ("packages/broken/package.json", "{ \"name\": "),
    ]);
    let manifests = collect_project_manifests(dir.path()).unwrap();
    let why = reasons(&manifests, "packages/broken/package.json");
    assert_eq!(why.len(), 1, "{:?}", manifests.refusals);
    assert!(why[0].contains("could not be parsed"), "{why:?}");
    assert!(manifests.examined.contains("packages/broken/package.json"));
}

#[test]
fn a_workspace_pattern_naming_no_member_is_a_gap() {
    let dir = tree(&[("package.json", r#"{"workspaces":["apps/*"]}"#)]);
    let manifests = collect_project_manifests(dir.path()).unwrap();
    let why = reasons(&manifests, "package.json");
    assert_eq!(why.len(), 1, "{:?}", manifests.refusals);
    assert!(why[0].contains("apps/*"), "{why:?}");
    assert!(manifests.ts_workspaces.is_empty());
}

#[test]
fn a_package_json_without_workspaces_maps_nothing_and_is_no_gap() {
    let dir = tree(&[("package.json", r#"{"name":"lone"}"#)]);
    let manifests = collect_project_manifests(dir.path()).unwrap();
    assert!(manifests.ts_workspaces.is_empty());
    assert!(manifests.refusals.is_empty(), "{:?}", manifests.refusals);
}

/// The manifest walk never enters a policy-excluded directory, so a workspace
/// that lists one links nothing there — and must not be charged with a broken
/// pattern for it. A pattern beside it that really names nothing still is.
#[test]
fn a_workspace_pattern_inside_an_excluded_directory_is_not_a_gap() {
    let dir = tree(&[
        (
            "package.json",
            r#"{"workspaces":["packages/*","./testdata/apps/*","testdata/gone/*","examples/*/testdata","examples/*/gone"]}"#,
        ),
        ("packages/ui/package.json", r#"{"name":"@acme/ui"}"#),
        (
            "examples/one/testdata/package.json",
            r#"{"name":"@acme/one"}"#,
        ),
        (
            "testdata/apps/fixture/package.json",
            r#"{"name":"@acme/fixture"}"#,
        ),
    ]);
    let manifests = collect_project_manifests(dir.path()).unwrap();
    let names: Vec<&str> = manifests
        .ts_workspaces
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    assert_eq!(names, ["@acme/ui"]);
    let why = reasons(&manifests, "package.json");
    assert_eq!(why.len(), 2, "{:?}", manifests.refusals);
    assert!(why[0].contains("examples/*/gone"), "{why:?}");
    assert!(why[1].contains("testdata/gone/*"), "{why:?}");
}

#[test]
fn a_pnpm_workspace_file_links_members_without_a_workspaces_field() {
    let dir = tree(&[
        ("package.json", r#"{"private":true}"#),
        (
            "pnpm-workspace.yaml",
            "packages:\n  - 'packages/*'\n  - '!packages/skip'\n  - gone/*\nlinkWorkspacePackages: true\n",
        ),
        ("packages/shared/package.json", r#"{"name":"@acme/shared"}"#),
        ("packages/skip/package.json", r#"{"name":"@acme/skip"}"#),
        ("tools/package.json", r#"{"name":"@acme/tools"}"#),
    ]);
    let manifests = collect_project_manifests(dir.path()).unwrap();
    let linked: Vec<_> = manifests
        .ts_workspaces
        .iter()
        .map(|package| (package.name.as_str(), package.dir.as_str()))
        .collect();
    assert_eq!(linked, [("@acme/shared", "packages/shared")]);
    let why = reasons(&manifests, "pnpm-workspace.yaml");
    assert!(why.len() == 1 && why[0].contains("gone/*"), "{why:?}");
}

#[test]
fn a_member_both_files_name_is_linked_once_and_a_broken_pnpm_list_is_a_gap() {
    let both = tree(&[
        ("package.json", r#"{"workspaces":["packages/*"]}"#),
        ("pnpm-workspace.yaml", "packages: ['packages/*']\n"),
        ("packages/a/package.json", r#"{"name":"a"}"#),
    ]);
    let manifests = collect_project_manifests(both.path()).unwrap();
    assert_eq!(manifests.ts_workspaces.len(), 1);
    assert!(manifests.refusals.is_empty(), "{:?}", manifests.refusals);

    let broken = tree(&[
        ("pnpm-workspace.yaml", "packages: ['packages/*',\n  'b']\n"),
        ("packages/a/package.json", r#"{"name":"a"}"#),
    ]);
    let manifests = collect_project_manifests(broken.path()).unwrap();
    assert!(manifests.ts_workspaces.is_empty());
    assert_eq!(reasons(&manifests, "pnpm-workspace.yaml").len(), 1);

    // pnpm keeps settings here too: no `packages:` key is no members, not a gap.
    let settings = tree(&[("pnpm-workspace.yaml", "onlyBuiltDependencies: [esbuild]\n")]);
    let manifests = collect_project_manifests(settings.path()).unwrap();
    assert!(manifests.refusals.is_empty(), "{:?}", manifests.refusals);
}

/// zod ignores `**/package.json` under its own package, because its build
/// writes stubs there, and commits the real one past the rule.
#[test]
fn a_member_manifest_an_ignore_rule_hides_is_still_linked() {
    let dir = tree(&[
        ("pnpm-workspace.yaml", "packages:\n  - packages/*\n"),
        ("packages/zod/.gitignore", "**/package.json\n"),
        ("packages/zod/package.json", r#"{"name":"zod"}"#),
        ("packages/zod/v4/package.json", r#"{"name":"stub"}"#),
        (".gitignore", "packages/built\n"),
        ("packages/built/package.json", r#"{"name":"built"}"#),
    ]);
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    let manifests = collect_project_manifests(dir.path()).unwrap();
    let names: Vec<_> = manifests
        .ts_workspaces
        .iter()
        .map(|package| package.name.as_str())
        .collect();
    // The ignored directory `built` holds no indexed source, so it stays out.
    assert_eq!(names, ["zod"]);
    assert!(manifests.refusals.is_empty(), "{:?}", manifests.refusals);
}

/// A manifest read past an ignore rule is in no file hash, so the pass names it
/// with the identity of the bytes it read. One the walk admits is not listed:
/// its file hash already answers.
#[test]
fn a_member_manifest_read_past_an_ignore_rule_is_listed_with_its_identity() {
    let files = |main: &'static str| {
        let dir = tree(&[
            (
                "package.json",
                r#"{"name":"root","workspaces":["packages/*"]}"#,
            ),
            (".gitignore", "packages/hidden/package.json\n"),
            ("packages/hidden/package.json", main),
            ("packages/seen/package.json", r#"{"name":"seen"}"#),
        ]);
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        dir
    };
    let first = files(r#"{"name":"hidden","main":"src/i.ts"}"#);
    let second = files(r#"{"name":"hidden","main":"src/j.ts"}"#);
    let read = |dir: &tempdir_lite::Dir| {
        collect_project_manifests(dir.path())
            .unwrap()
            .unindexed_manifests
    };
    let (before, after) = (read(&first), read(&second));
    let paths = |rows: &[(String, u64)]| -> Vec<String> {
        rows.iter().map(|(path, _)| path.clone()).collect()
    };
    assert_eq!(paths(&before), ["packages/hidden/package.json"]);
    assert_eq!(paths(&after), ["packages/hidden/package.json"]);
    assert_ne!(before[0].1, after[0].1, "the identity follows the bytes");
    assert_eq!(before, read(&first), "and is stable for the same bytes");
}

/// SvelteKit writes `.svelte-kit/tsconfig.json`, ignores it, and has the
/// project's own config extend it.
#[test]
fn a_config_reached_through_extends_is_listed_with_its_identity() {
    let read = |target: &str| {
        let generated = format!(
            r#"{{"compilerOptions":{{"baseUrl":"..","paths":{{"@lib/*":["{target}/*"]}}}}}}"#
        );
        let dir = tree(&[
            ("tsconfig.json", r#"{"extends":"./gen/tsconfig.json"}"#),
            ("gen/tsconfig.json", &generated),
            (".gitignore", "gen\n"),
        ]);
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        collect_project_manifests(dir.path())
            .unwrap()
            .unindexed_manifests
    };
    let (before, after) = (read("a"), read("b"));
    assert_eq!(before.len(), 1, "{before:?}");
    assert_eq!(before[0].0, "gen/tsconfig.json");
    assert_ne!(before, after, "the identity follows the bytes");
}
