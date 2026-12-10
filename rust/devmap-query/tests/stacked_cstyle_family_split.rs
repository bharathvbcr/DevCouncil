//! The stacked (delta over base) resolver filters cross-file candidates through
//! `LangFamily::admits`, following the CStyle split: a bare call in a delta
//! file reaches a same-named declaration in the base only inside its own group
//! (C-like, Java, C#), while Kotlin and Java cross only through qualified
//! member calls (`resolve_stacked_jvm_qualified_member`).
//!
//! This file owns its process: it shells out to `git`, and the in-crate stacked
//! tests hold a lock around the `git` path that a shared target would not honour.
//!
//! Every test here is already `#[cfg(unix)]`; gating the file keeps its helpers
//! from being dead code on targets where no test uses them.
#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use devmap_extract::paths::store_path;
use devmap_query::{provision_stacked_worktree, Cancel, StackedStore};
use devmap_store::{GenerationWriteOpts, Store};

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn scratch(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("devmap-cstyle-split-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A committed, indexed anchor holding `files`, and a lane provisioned over it.
fn lane_over(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let root = scratch(tag);
    let anchor = root.join("anchor");
    for (rel, text) in files {
        let path = anchor.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    fs::write(anchor.join(".gitignore"), ".devmap/\n.devcouncil/\n").unwrap();
    git(&anchor, &["init", "-b", "main"]);
    git(&anchor, &["add", "."]);
    git(&anchor, &["commit", "-m", "initial"]);

    let db_path = store_path(&anchor);
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let store = Store::open(&db_path).unwrap();
    store
        .bind_repo_root(&anchor.canonicalize().unwrap())
        .unwrap();
    let exts: Vec<_> = files
        .iter()
        .map(|(rel, text)| devmap_extract::extract_file(rel, text))
        .collect();
    let mut resolver = devmap_resolve::Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).unwrap();
    let analysis = devmap_analyze::analyze(&exts, &res);
    store
        .save_generation_with_metadata(
            &exts,
            &res,
            &analysis,
            GenerationWriteOpts::default(),
            &git(&anchor, &["rev-parse", "HEAD"]),
        )
        .unwrap();
    let _ = store.write_latest_csr_sidecar().unwrap();
    drop(store);

    let lane = root.join("lane");
    git(
        &anchor,
        &["worktree", "add", "-b", "lane", lane.to_str().unwrap()],
    );
    provision_stacked_worktree(&anchor, &lane).unwrap();
    (root, lane)
}

/// Resolved `Calls` edges of `symbol` as the merged (base + delta) index holds
/// them, `(target_file, target_symbol, resolution)`. `edges_for_symbol` is not
/// used: it returns the delta's raw, name-keyed call records, which carry no
/// family.
fn call_targets(lane: &Path, file: &str, symbol: &str) -> Vec<(String, String, String)> {
    let store = StackedStore::open(lane).unwrap();
    let edges = store
        .file_edges(file, 0.0, &Cancel::new())
        .unwrap()
        .expect("the delta file is indexed")
        .edges;
    edges
        .into_iter()
        .filter(|e| e.edge_kind == "Calls" && e.source_symbol == format!("{file}::{symbol}"))
        .map(|e| {
            (
                e.target_file,
                e.target_symbol,
                e.resolution.unwrap_or_default(),
            )
        })
        .collect()
}

fn write(lane: &Path, rel: &str, text: &str) {
    let path = lane.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

/// The stacked resolver binds `ImportScoped` when exactly one candidate sits in
/// the caller's own directory, whatever its family, so a caller placed beside
/// its target would pass with or without the split. Every caller here lives in
/// a directory of its own, so the only rung that can bind is the global one:
/// before the split three cross-group namesakes made it ambiguous (no edge) or
/// admitted a wrong-group target; after it, one same-group candidate is a
/// `UniqueGlobal`.
///
/// Two sites compare families: the delta-to-delta loop (`other_ext` in
/// `added_extractions`) and the base loop (`base_symbols_for_callee`). The
/// first four callers exercise the base site, the `dd_*` pair the delta site.
fn staged_lane(tag: &str) -> (PathBuf, PathBuf) {
    let (root, lane) = lane_over(
        tag,
        &[
            (
                "lib/lib.c",
                "int only_c(int x) { return x; }\nint shared_name(int x) { return x; }\n",
            ),
            (
                "jv/Sh.java",
                "package jv;\npublic class Sh { public static int shared_name(int x) { return x; } }\n",
            ),
            (
                "cs0/Sh.cs",
                "class Sh2 { static int shared_name(int x) { return x; } }\n",
            ),
        ],
    );
    // Base-site callers, each in its own directory.
    write(
        &lane,
        "app/ns.c",
        "int c_uses_shared(int v) { return shared_name(v); }\n",
    );
    write(
        &lane,
        "app2/Use.cs",
        "class V { static int go() { return shared_name(1); } }\n",
    );
    write(
        &lane,
        "app3/Use.java",
        "import static jv.Sh.shared_name;\nclass U { int go() { return shared_name(1); } }\n",
    );
    write(
        &lane,
        "app4/JC.java",
        "class JC { int go() { return only_c(1); } }\n",
    );
    // Delta-to-delta: a delta Java declaration, a delta C caller (negative), a
    // delta Java caller (positive), and a delta C declaration with a C caller.
    write(
        &lane,
        "d1/Decl.java",
        "package d1;\npublic class Decl { public static int dd_name(int x) { return x; } }\n",
    );
    write(
        &lane,
        "d2/Call.c",
        "int c_calls_dd(int v) { return dd_name(v); }\n",
    );
    write(
        &lane,
        "d3/Call.java",
        "import static d1.Decl.dd_name;\nclass JD { int go() { return dd_name(1); } }\n",
    );
    write(&lane, "d4/Decl2.c", "int dd_c(int x) { return x; }\n");
    write(
        &lane,
        "d5/Call2.c",
        "int c_calls_ddc(int v) { return dd_c(v); }\n",
    );
    let mut store = StackedStore::open(&lane).unwrap();
    store.sync_worktree().unwrap();
    (root, lane)
}

fn assert_unique(lane: &Path, file: &str, sym: &str, target_file: &str, target_sym: &str) {
    assert_eq!(
        call_targets(lane, file, sym),
        vec![(
            target_file.to_string(),
            target_sym.to_string(),
            "UniqueGlobal".to_string()
        )],
        "{file}::{sym}"
    );
}

fn assert_none(lane: &Path, file: &str, sym: &str) {
    let got = call_targets(lane, file, sym);
    assert!(got.is_empty(), "{file}::{sym} must bind nothing: {got:?}");
}

/// Base site, C caller: three namesakes, one in its group.
#[cfg(unix)]
#[test]
fn a_delta_c_call_binds_the_c_like_base_declaration_uniquely() {
    let (root, lane) = staged_lane("c");
    assert_unique(
        &lane,
        "app/ns.c",
        "c_uses_shared",
        "lib/lib.c",
        "lib/lib.c::shared_name",
    );
    let _ = fs::remove_dir_all(root);
}

/// Base site, C# caller.
#[cfg(unix)]
#[test]
fn a_delta_csharp_call_binds_the_csharp_base_declaration_uniquely() {
    let (root, lane) = staged_lane("cs");
    assert_unique(
        &lane,
        "app2/Use.cs",
        "V.go",
        "cs0/Sh.cs",
        "cs0/Sh.cs::Sh2.shared_name",
    );
    let _ = fs::remove_dir_all(root);
}

/// Base site, Java callers: the namesake call binds Java's own, and a Java call
/// of a name only C declares binds nothing.
#[cfg(unix)]
#[test]
fn a_delta_java_call_binds_the_java_base_declaration_and_never_a_c_one() {
    let (root, lane) = staged_lane("java");
    assert_import_scoped(
        &lane,
        "app3/Use.java",
        "U.go",
        "jv/Sh.java",
        "jv/Sh.java::Sh.shared_name",
    );
    assert_none(&lane, "app4/JC.java", "JC.go");
    let _ = fs::remove_dir_all(root);
}

/// Delta-to-delta site: a delta C call of a name only a delta Java file
/// declares binds nothing; a delta Java call of it, and a delta C call of a
/// delta C declaration, bind inside their own groups.
#[cfg(unix)]
#[test]
fn a_delta_call_binds_another_delta_files_declaration_only_inside_its_group() {
    let (root, lane) = staged_lane("dd");
    assert_none(&lane, "d2/Call.c", "c_calls_dd");
    assert_import_scoped(
        &lane,
        "d3/Call.java",
        "JD.go",
        "d1/Decl.java",
        "d1/Decl.java::Decl.dd_name",
    );
    assert_unique(
        &lane,
        "d5/Call2.c",
        "c_calls_ddc",
        "d4/Decl2.c",
        "d4/Decl2.c::dd_c",
    );
    let _ = fs::remove_dir_all(root);
}

fn assert_import_scoped(lane: &Path, file: &str, sym: &str, target_file: &str, target_sym: &str) {
    assert_eq!(
        call_targets(lane, file, sym),
        vec![(
            target_file.to_string(),
            target_sym.to_string(),
            "ImportScoped".to_string()
        )],
        "{file}::{sym}"
    );
}

/// Delta Kotlin reaches a base Java static member via explicit import or same
/// package (`jvm_qualified_member` parity), while a bare call stays unbound.
#[cfg(unix)]
#[test]
fn a_delta_kotlin_qualified_call_binds_base_java_while_bare_call_abstains() {
    let (root, lane) = lane_over(
        "kt-base-java",
        &[(
            "jvm/com/fx/LegacyMath.java",
            "package com.fx;\npublic class LegacyMath { public static int twice(int x) { return x * 2; } }\n",
        )],
    );
    write(
        &lane,
        "app/com/other/Imported.kt",
        "package com.other\nimport com.fx.LegacyMath\nfun run(): Int { return LegacyMath.twice(2) }\n",
    );
    write(
        &lane,
        "jvm/com/fx/SamePkg.kt",
        "package com.fx\nfun runSame(): Int { return LegacyMath.twice(3) }\n",
    );
    write(
        &lane,
        "app/com/other/Bare.kt",
        "package com.other\nfun runBare(): Int { return twice(4) }\n",
    );
    let mut store = StackedStore::open(&lane).unwrap();
    store.sync_worktree().unwrap();

    assert_import_scoped(
        &lane,
        "app/com/other/Imported.kt",
        "run",
        "jvm/com/fx/LegacyMath.java",
        "jvm/com/fx/LegacyMath.java::LegacyMath.twice",
    );
    assert_import_scoped(
        &lane,
        "jvm/com/fx/SamePkg.kt",
        "runSame",
        "jvm/com/fx/LegacyMath.java",
        "jvm/com/fx/LegacyMath.java::LegacyMath.twice",
    );
    assert_none(&lane, "app/com/other/Bare.kt", "runBare");
    let _ = fs::remove_dir_all(root);
}

/// Delta Java reaches a base Kotlin object member via `.INSTANCE` (same package
/// and fully qualified `com.fx.Registry.INSTANCE.register(...)`).
#[cfg(unix)]
#[test]
fn a_delta_java_qualified_call_binds_base_kotlin_object_member() {
    let (root, lane) = lane_over(
        "java-base-kt",
        &[(
            "jvm/com/fx/Reg.kt",
            "package com.fx\nobject Registry { fun register(n: Int): Int { return n } }\n",
        )],
    );
    write(
        &lane,
        "jvm/com/fx/UseSame.java",
        "package com.fx;\npublic class UseSame { void go() { Registry.INSTANCE.register(1); } }\n",
    );
    write(
        &lane,
        "other/com/other/UseFq.java",
        "package com.other;\npublic class UseFq { void go() { com.fx.Registry.INSTANCE.register(2); } }\n",
    );
    let mut store = StackedStore::open(&lane).unwrap();
    store.sync_worktree().unwrap();

    assert_import_scoped(
        &lane,
        "jvm/com/fx/UseSame.java",
        "UseSame.go",
        "jvm/com/fx/Reg.kt",
        "jvm/com/fx/Reg.kt::Registry.register",
    );
    assert_import_scoped(
        &lane,
        "other/com/other/UseFq.java",
        "UseFq.go",
        "jvm/com/fx/Reg.kt",
        "jvm/com/fx/Reg.kt::Registry.register",
    );
    let _ = fs::remove_dir_all(root);
}

/// Delta-to-delta Kotlin -> Java qualified call crosses via the JVM bridge.
#[cfg(unix)]
#[test]
fn a_delta_kotlin_qualified_call_binds_a_delta_java_member() {
    let (root, lane) = lane_over(
        "kt-delta-java",
        &[("seed/init.py", "def seed():\n    return 1\n")],
    );
    write(
        &lane,
        "d1/com/fx/DeltaMath.java",
        "package com.fx;\npublic class DeltaMath { public static int triple(int x) { return x * 3; } }\n",
    );
    write(
        &lane,
        "d2/com/app/Caller.kt",
        "package com.app\nimport com.fx.DeltaMath\nfun go(): Int { return DeltaMath.triple(3) }\n",
    );
    let mut store = StackedStore::open(&lane).unwrap();
    store.sync_worktree().unwrap();

    assert_import_scoped(
        &lane,
        "d2/com/app/Caller.kt",
        "go",
        "d1/com/fx/DeltaMath.java",
        "d1/com/fx/DeltaMath.java::DeltaMath.triple",
    );
    let _ = fs::remove_dir_all(root);
}
