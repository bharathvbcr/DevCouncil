//! What a store says of a program is how it is built, not what its string
//! literals say. An exported archive holds none of them, and a store that an
//! earlier extractor wrote is cleaned by the first build after it: rows,
//! compressed documents, full-text terms and freed pages alike.
//!
//! Every place a literal can stand has a word of its own, so a word that is
//! found names the place it came from. The search ignores case, because the
//! full-text indexes keep lower-case terms.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

/// `@place@` is replaced by that place's word.
const SOURCES: &[(&str, &str)] = &[
    (
        "app.py",
        r#""""@pymodule@"""
import requests, subprocess
KEY = "@pyconst@"
class C:
    """@pyclass@"""
    url = "@pyattr@"
    def f(self, p="@pydefault@"):
        """@pydoc@"""
        connect("@pyrecv@").status()
        table["@pysub@"].run()
        getattr(connect("@pydyn@"), "@pyprefix@_" + p)()
        requests.get("https://example.invalid/@pyurl@")
        requests.get("/api/x?q=@pyquery@")
        subprocess.run(["@pycmd@", "x"])
        f"{p}@pyfstr@".join(b)
        raise ValueError("@pyerror@")
"#,
    ),
    (
        "app.js",
        r##"const KEY = "@jsconst@";
export function f(p = "@jsdefault@") {
  connect("@jsrecv@").status(); table["@jssub@"].run(); (`@jstpl@${p}`).trim();
  fetch("/api/x?q=@jsquery@").then(r => r.json());
  document.querySelector("#@jsselector@").focus();
  el.addEventListener("@jsevent@", go); throw new Error("@jserror@");
}
export async function g() {
  const answer = await fetch("/api/y", { method: "@jsverb@" });
  return answer["@jskey@"];
}
app.get("/x", auth("@jsmiddle@"), f);
register(connect("@jsobject@").create({ run() { f(); } }));
"##,
    ),
    (
        "app.go",
        r#"package p

import "os/exec"

const Bin = "@goconst@"

// F is @gocomment@.
func F() {
	connect("@gorecv@").Status()
	table["@gosub@"].Run()
	exec.Command("@gocmd@", "a").Run()
	exec.LookPath("@golook@")
	panic("@goerror@")
}
"#,
    ),
    (
        "app.rs",
        r##"const KEY: &str = "@rsconst@";
/// @rsdoc@
pub fn f<'a>(x: &'a str) {
    connect("@rsrecv@").status();
    table["@rssub@"].run();
    Command::new("@rscmd@").spawn();
    r#"@rsraw@"#.len();
    panic!("@rserror@");
}
"##,
    ),
    (
        "App.java",
        r#"class App {
  static final String K = "@javaconst@";
  void f() {
    var a = connect("@javarecv@").status();
    new Conn("@javactor@").open();
    throw new E("@javaerror@");
  }
}
"#,
    ),
    (
        "App.kt",
        r#"class App {
  val k = "@ktconst@"
  fun f(p: String = "@ktdefault@") {
    connect("@ktrecv@").status()
    with(connect("@ktwith@")) { run() }
  }
}
"#,
    ),
    (
        "App.cs",
        r#"class App {
  const string K = "@csconst@";
  void F() { Connect("@csrecv@").Status(); new Conn("@csctor@").Open(); }
}
"#,
    ),
    (
        "app.php",
        r#"<?php class App {
  const K = "@phpconst@";
  function f($p = '@phpdefault@') { connect('@phprecv@')->status(); connect('@phpchain@')->open()->status(); $t['@phpsub@']->run(); }
}
"#,
    ),
    (
        "app.rb",
        r#"class App
  K = "@rbconst@"
  def f(p = '@rbdefault@')
    connect("@rbrecv@").status
    %w(@rbwords@ b).each(&:x)
  end
end
"#,
    ),
    (
        "app.swift",
        r#"class App {
  let k = "@swiftconst@"
  func f(p: String = "@swiftdefault@") { connect("@swiftrecv@").status() }
}
"#,
    ),
    (
        "app.lua",
        r#"local K = "@luaconst@"
function f() connect("@luarecv@"):status(); g([[@lualong@]]) end
"#,
    ),
];

/// Statements that load something and say more than what they load.
const IMPORTS: &[(&str, &str)] = &[
    (
        "main.tf",
        "module \"db\" {\n  source = \"./db\"\n  password = \"@tfmodule@\"\n}\n",
    ),
    ("load.sh", "#!/bin/bash\nsource ./env.sh @sharg@\n"),
    (
        "load.ps1",
        "Import-Module ./Tools.psm1 -ArgumentList \"@psmodule@\"\n. ./env.ps1 \"@psdot@\"\n",
    ),
    (
        "load.py",
        "import runpy\nrunpy.run_path(\"t.py\", init_globals={\"TOKEN\": \"@pyrunpath@\"})\n",
    ),
    ("load.r", "source(\"env.R\", local = \"@rsource@\")\n"),
    (
        "load.js",
        "const a = require(connect(\"@jsrequire@\").path);\nconst b = import(`./${pick(\"@jsimport@\")}`);\n",
    ),
];

fn word(place: &str) -> String {
    format!("qz{place}9k")
}

/// `text` with its places filled in, and their words.
fn filled(text: &str) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut words = Vec::new();
    for (at, part) in text.split('@').enumerate() {
        if at % 2 == 1 {
            words.push(word(part));
            out.push_str(&word(part));
        } else {
            out.push_str(part);
        }
    }
    (out, words)
}

fn scratch(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "devmap-withheld-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            // Git for Windows checks a clone or a worktree out with CRLF under
            // its default autocrlf=true, so its files would not be the root's.
            "-c",
            "core.autocrlf=false",
        ])
        // git cannot create directories under a `\\?\` verbatim path, which is
        // what `canonicalize` gives on Windows.
        .args(args.iter().map(|arg| arg.trim_start_matches(r"\\?\")))
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn devmap(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_devmap"))
        .arg("--root")
        .arg(root)
        .args(args)
        .current_dir(root)
        .env_remove("DEVMAP_HOME")
        .env_remove("DEVMAP_CACHE_ENCRYPTION_KEY")
        .env_remove("DEVMAP_CACHE_SIGNING_KEY")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("RAYON_NUM_THREADS", "2")
        .output()
        .expect("run devmap")
}

fn succeed(root: &Path, args: &[&str]) -> String {
    let out = devmap(root, args);
    assert!(
        out.status.success(),
        "devmap {args:?} failed:\n{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn store_of(root: &Path) -> PathBuf {
    root.join(".devmap/codeintel/devmap.sqlite")
}

/// A committed project with a word in every place, built once.
fn project(tag: &str) -> (PathBuf, Vec<String>) {
    let root = scratch(tag);
    fs::write(root.join(".gitignore"), ".devmap/\n").unwrap();
    let mut words = Vec::new();
    for (path, text) in SOURCES.iter().chain(IMPORTS) {
        let (text, mut here) = filled(text);
        fs::write(root.join(path), text).unwrap();
        words.append(&mut here);
    }
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    succeed(&root, &["build", "--manifest"]);
    (root, words)
}

/// Every `(word, place)` found in the files under `dir`.
fn found(dir: &Path, words: &[String]) -> BTreeSet<(String, String)> {
    let mut hits = BTreeSet::new();
    let mut look = |place: &str, bytes: &[u8]| {
        let text = String::from_utf8_lossy(bytes).to_lowercase();
        for word in words {
            if text.contains(word) {
                hits.insert((word.clone(), place.to_string()));
            }
        }
    };
    let mut pending = vec![dir.to_path_buf()];
    while let Some(at) = pending.pop() {
        for entry in fs::read_dir(&at).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let bytes = fs::read(&path).unwrap();
            look(&path.display().to_string(), &bytes);
            // Caches are compressed, some of them behind a header.
            const ZSTD: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
            let head = &bytes[..bytes.len().min(600)];
            if let Some(at) = head.windows(4).position(|start| start == ZSTD) {
                if let Ok(text) = zstd::stream::decode_all(&bytes[at..]) {
                    look(&format!("{} unpacked", path.display()), &text);
                }
            }
            if path.extension().is_some_and(|kind| kind == "sqlite") {
                look_into_store(&path, &mut look);
            }
        }
    }
    hits
}

fn look_into_store(path: &Path, look: &mut impl FnMut(&str, &[u8])) {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE).unwrap();
    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in &tables {
        let mut rows = conn.prepare(&format!("SELECT * FROM \"{table}\"")).unwrap();
        let columns: Vec<String> = rows.column_names().map(str::to_string).collect();
        let mut rows = rows.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for (at, column) in columns.iter().enumerate() {
                let place = format!("{table}.{column}");
                match row.get_ref(at).unwrap() {
                    ValueRef::Text(text) => look(&place, text),
                    ValueRef::Blob(blob) => {
                        look(&place, blob);
                        if let Ok(text) = devmap_store::inflate_json_frame(blob, "a stored value") {
                            look(&place, text.as_bytes());
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    for index in tables.iter().filter(|table| table.ends_with("_fts")) {
        for word in devmap_store::full_text::words_of_deleted_rows(&conn, index).unwrap() {
            look(&format!("{index}, a word of a deleted row"), &word);
        }
        conn.execute_batch(&format!(
            "CREATE VIRTUAL TABLE temp.terms USING fts5vocab(main, {index}, row)"
        ))
        .unwrap();
        let terms: Vec<String> = conn
            .prepare("SELECT term FROM temp.terms")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        look(&format!("the terms of {index}"), terms.join(" ").as_bytes());
        conn.execute_batch("DROP TABLE temp.terms").unwrap();
    }
}

/// The latest generation's edges and dead-code verdicts, by name.
fn graph(root: &Path) -> Vec<String> {
    let conn = Connection::open(store_of(root)).unwrap();
    let mut rows: Vec<String> = [
        "SELECT s.text || ' ' || edge_kind || ' ' || COALESCE(resolution, '') || ' '
                || confidence || ' ' || t.text
           FROM edge_facts
           JOIN symbol_texts s ON s.id = source_id
           JOIN symbol_texts t ON t.id = target_id
          WHERE valid_to IS NULL",
        "SELECT file_path || ' ' || symbol_name || ' ' || confidence || ' ' || is_exempt
           FROM generation_dead_symbols
          WHERE generation_id = (SELECT MAX(id) FROM generations)",
    ]
    .iter()
    .flat_map(|sql| {
        let mut rows = conn.prepare(sql).unwrap();
        let rows = rows.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<Vec<String>, _>>().unwrap()
    })
    .collect();
    rows.sort();
    rows
}

/// A stripped document no longer says all that its file does. The next build
/// must read the file again, or what a literal led to is lost for good.
#[test]
fn a_build_on_an_unpacked_store_finds_what_a_fresh_one_does() {
    let (root, _) = project("rebuilt");
    fs::write(
        root.join("jobs.py"),
        "class Jobs:\n    def run_mail(self):\n        return 1\n\n    \
         def run_disk(self):\n        return 2\n\n    def start(self, kind):\n        \
         return getattr(self, \"run_\" + kind)()\n",
    )
    .unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "y"]);
    succeed(&root, &["build", "--manifest"]);
    let archive = root.join("packed.tar.gz");
    let archive = archive.to_str().unwrap();
    succeed(
        &root,
        &["cache", "pack", "--allow-plaintext", "--out", archive],
    );
    let copies = scratch("rebuilt-copies");
    let [unpacked, fresh] = ["unpacked", "fresh"].map(|name| {
        let copy = copies.join(name);
        git(&root, &["clone", "-q", ".", copy.to_str().unwrap()]);
        copy
    });
    succeed(
        &unpacked,
        &[
            "cache",
            "unpack",
            "--in",
            archive,
            "--allow-plaintext",
            "--allow-foreign-repo",
        ],
    );
    // Answered from as it is: its rows were made from the whole documents.
    let status: Value = serde_json::from_str(&succeed(&unpacked, &["status", "--json"])).unwrap();
    assert_eq!(status["analyzer_freshness"], true, "{status}");
    assert_eq!(graph(&unpacked), graph(&root));

    // A lane would resolve its edits from the documents, so not from these.
    let lane = scratch("rebuilt-lane").join("lane");
    let at = lane.to_str().unwrap();
    git(&unpacked, &["worktree", "add", "-q", "--detach", at]);
    let args = ["seed", "--stacked", "--from", unpacked.to_str().unwrap()];
    let refused = devmap(&lane, &args);
    let said = String::from_utf8_lossy(&refused.stderr).into_owned()
        + &String::from_utf8_lossy(&refused.stdout);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("archive without literals"), "{said}");

    for copy in [&unpacked, &fresh] {
        fs::write(copy.join("more.py"), "def more():\n    return 1\n").unwrap();
        succeed(copy, &["build", "--manifest"]);
    }
    let expected = graph(&fresh);
    assert!(
        expected.iter().any(|row| row.contains("Dispatch")),
        "nothing here depends on a literal: {expected:#?}"
    );
    assert_eq!(graph(&unpacked), expected);
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&copies);
}

/// Make the store look like one an earlier extractor wrote, before there was a
/// mark for a clean one.
fn age(root: &Path) {
    age_to(root, 148, 0);
}

fn current_extractor() -> i32 {
    let version = devmap_extract::cache::EXTRACTION_SCHEMA_VERSION;
    version.parse().unwrap()
}

/// [`age`] to an extractor of choice, and the mark its clean-up left.
fn age_to(root: &Path, extractor: i32, mark: i32) {
    let conn = Connection::open(store_of(root)).unwrap();
    let aged = conn
        .execute(
            "UPDATE file_payloads
                SET analyzer_version = substr(analyzer_version, 1, instr(analyzer_version, ':'))
                                       || 'extract-v' || ?1",
            [extractor],
        )
        .unwrap();
    assert!(aged > 0);
    conn.pragma_update(None, "application_id", mark).unwrap();
}

/// What `status` says of text that may be left over.
fn older_text_pending(root: &Path) -> Value {
    let status: Value = serde_json::from_str(&succeed(root, &["status", "--json"])).unwrap();
    status["older_text_pending"].clone()
}

#[test]
fn a_packed_store_holds_no_literal() {
    let (root, words) = project("pack");
    let before = found(&root.join(".devmap"), &words);
    let places: BTreeSet<_> = before.iter().map(|(word, _)| word).collect();
    assert!(
        places.len() > 40,
        "too few places are searched: {before:#?}"
    );

    let archive = root.join("packed.tar.gz");
    let packed: Value = serde_json::from_str(&succeed(
        &root,
        &[
            "--json",
            "cache",
            "pack",
            "--allow-plaintext",
            "--out",
            archive.to_str().unwrap(),
        ],
    ))
    .unwrap();
    assert_eq!(packed["literals_stripped"], true, "{packed}");

    let other = scratch("unpacked");
    git(
        &root,
        &["clone", "-q", ".", other.join("clone").to_str().unwrap()],
    );
    let other = other.join("clone");
    succeed(
        &other,
        &[
            "--json",
            "cache",
            "unpack",
            "--in",
            archive.to_str().unwrap(),
            "--allow-plaintext",
            "--allow-foreign-repo",
        ],
    );
    let after = found(&other.join(".devmap"), &words);
    assert!(after.is_empty(), "the archive still holds {after:#?}");

    // What is left is a store: it answers, and builds on.
    let hits = succeed(&other, &["search", "App", "--json"]);
    assert!(hits.contains("App.java"), "{hits}");
    fs::write(other.join("more.py"), "def more():\n    return f()\n").unwrap();
    succeed(&other, &["build", "--manifest"]);
    assert!(succeed(&other, &["search", "more", "--json"]).contains("more.py"));
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&other);
}

#[test]
fn the_first_build_after_an_earlier_extractor_leaves_nothing_it_stored() {
    // 155 was handed out twice: main's withheld less than the one that marked
    // its stores. A mark is the bare number of the extractor, or that and the
    // number of the clean-up. A store of the current extractor can bear the
    // mark of an earlier clean-up, but not one that vouches for it.
    let current = current_extractor();
    let stores = BTreeSet::from([
        (148, 0),
        (155, 0),
        (155, 155),
        (156, 156),
        (156, 15601),
        (current, current),
    ]);
    for (extractor, mark) in stores {
        if mark <= current * 100 {
            leaves_nothing_of(extractor, mark);
        }
    }
}

fn leaves_nothing_of(extractor: i32, mark: i32) {
    let (root, words) = project("aged");
    age_to(&root, extractor, mark);
    // Two caches of what a resolver read, as a build with a language server
    // leaves them.
    let state = root.join(".devmap");
    let caches = [
        state.join("resolution-reuse-47-zst2"),
        state.join("lsp-reuse-47-zst1"),
        devmap_store::reuse_cache::reuse_dir(&root),
        devmap_store::reuse_cache::lsp_reuse_dir(&root),
    ]
    .map(|cache| {
        fs::create_dir_all(&cache).unwrap();
        let blob = zstd::stream::encode_all(words[0].as_bytes(), 1).unwrap();
        fs::write(cache.join("0.json.zst"), blob).unwrap();
        cache
    });
    let before = found(&root.join(".devmap"), &words);
    for cache in &caches {
        let cache = cache.display().to_string();
        assert!(before.iter().any(|(_, place)| place.starts_with(&cache)));
    }
    let pending_before = older_text_pending(&root);

    // Gone from the source, so the store has no reason to hold any of it.
    for (path, _) in SOURCES.iter().chain(IMPORTS) {
        fs::write(root.join(path), "").unwrap();
    }
    fs::write(root.join("left.py"), "def left():\n    return 1\n").unwrap();
    succeed(&root, &["build", "--manifest"]);
    let after = found(&root.join(".devmap"), &words);
    assert!(after.is_empty(), "from {extractor}/{mark}: {after:#?}");
    assert_eq!(pending_before, true, "from {extractor}/{mark}");
    assert_eq!(older_text_pending(&root), false);
    assert!(succeed(&root, &["search", "left", "--json"]).contains("left.py"));
    let _ = fs::remove_dir_all(&root);
}

/// A lane shares its base with others and cannot clean it.
#[test]
fn a_store_that_was_not_cleaned_is_no_base_for_a_lane() {
    let (root, _) = project("lane");
    let lane = scratch("lane-worktree").join("lane");
    git(
        &root,
        &["worktree", "add", "-q", "--detach", lane.to_str().unwrap()],
    );
    age(&root);
    let args = ["seed", "--stacked", "--from", root.to_str().unwrap()];
    let refused = devmap(&lane, &args);
    let said = String::from_utf8_lossy(&refused.stderr).into_owned()
        + &String::from_utf8_lossy(&refused.stdout);
    assert!(!refused.status.success(), "{said}");
    assert!(said.contains("run `devmap build`"), "{said}");
    succeed(&root, &["build", "--manifest"]);
    succeed(&lane, &args);

    // What the lane itself wrote with an earlier extractor goes as well.
    fs::write(
        lane.join("app.py"),
        "def f():\n    connect(\"qzlane9k\").status()\n",
    )
    .unwrap();
    succeed(&lane, &["seed", "--sync-delta"]);
    let delta = lane.join(".devmap/codeintel/delta.sqlite");
    let words = ["qzlane9k".to_string()];
    let state = lane.join(".devmap");
    assert!(!found(&state, &words).is_empty(), "the lane has a delta");
    Connection::open(&delta)
        .unwrap()
        .execute(
            "UPDATE delta_meta SET value = '148' WHERE key = 'extraction_schema_version'",
            [],
        )
        .unwrap();
    let aged = fs::read(&delta).unwrap();
    fs::write(lane.join("app.py"), "def f():\n    return 1\n").unwrap();
    for step in [&args[..], &["seed", "--sync-delta"]] {
        fs::write(&delta, &aged).unwrap();
        // Somebody writes to it: it cannot be asked, and is not passed over.
        let writer = Connection::open(&delta).unwrap();
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(!devmap(&lane, step).status.success(), "{step:?}");
        writer.execute_batch("ROLLBACK").unwrap();
        drop(writer);
        assert!(!found(&state, &words).is_empty());
        succeed(&lane, step);
        let after = found(&state, &words);
        assert!(
            after.is_empty(),
            "{step:?}: the lane still holds {after:#?}"
        );
    }

    // A writer that was killed in a transaction leaves its journal. Only a
    // writable open can roll it back, which is what a sync does.
    let copy = scratch("lane-killed").join("delta.sqlite");
    let journal = |db: &Path| PathBuf::from(format!("{}-journal", db.display()));
    fs::write(&copy, &aged).unwrap();
    let killed = Connection::open(&copy).unwrap();
    killed
        .execute_batch("PRAGMA cache_size = 1; BEGIN IMMEDIATE")
        .unwrap();
    for at in 0..400 {
        killed
            .execute(
                "INSERT INTO delta_files (path, content_hash, tombstoned, updated_at_ms)
                 VALUES (?1, ?2, 1, 1)",
                (format!("{at}.py"), "x".repeat(2000)),
            )
            .unwrap();
    }
    for step in [&args[..], &["seed", "--sync-delta"]] {
        fs::copy(&copy, &delta).unwrap();
        fs::copy(journal(&copy), journal(&delta)).unwrap();
        assert!(devmap_store::DeltaStore::open_read_only(&delta).is_err());
        let out = devmap(&lane, step);
        let said = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            out.status.success() || said.contains("run `devmap seed --sync-delta`"),
            "{step:?}: {said}"
        );
        succeed(&lane, &["seed", "--sync-delta"]);
        let after = found(&state, &words);
        assert!(
            after.is_empty(),
            "{step:?} after a killed writer: {after:#?}"
        );
        succeed(&lane, &["search", "f", "--json"]);
    }
    drop(killed);
    let _ = fs::remove_dir_all(&root);
}

/// Exported files repeat what the rows said. They are written again before the
/// store counts as clean, each by whose it is.
#[test]
fn a_clean_up_renews_the_exported_files() {
    let word = ["qzexported9k".to_string()];
    let mark = |file: &Path, ours: bool| {
        let mut exported: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
        exported["left"] = word[0].as_str().into();
        if !ours {
            exported["map_engine"] = "another".into();
        }
        fs::write(file, exported.to_string()).unwrap();
    };
    for case in [
        "ours",
        "foreign map",
        "linked directory",
        "new store",
        "none",
        "no room",
        "another store",
    ] {
        // A read-only directory keeps nobody from writing on Windows.
        if cfg!(not(unix)) && ["linked directory", "no room"].contains(&case) {
            continue;
        }
        let root = scratch("exported");
        fs::write(root.join("app.py"), "def f():\n    return 1\n").unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "x"]);
        succeed(&root, &["build"]);
        let state = root.join(".devmap");
        let [map, graph, compact, page] = [
            "repo_map.json",
            "graph/code_graph.json",
            "graph/code_graph.compact.json",
            "map.html",
        ]
        .map(|name| state.join(name));
        if case != "none" {
            let compact = compact.to_str().unwrap();
            succeed(&root, &["manifest", "--compact-graph-output", compact]);
            fs::write(&page, "<p>").unwrap();
            mark(&map, !["foreign map", "linked directory"].contains(&case));
            mark(&graph, true);
            mark(Path::new(compact), true);
        }
        age(&root);
        fs::write(root.join("app.py"), "def g():\n    return 1\n").unwrap();
        let build = || {
            let out = devmap(&root, &["build"]);
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(out.status.success(), "{case}: {said}");
            said
        };
        let places = || -> BTreeSet<PathBuf> {
            found(&state, &word)
                .into_iter()
                .map(|(_, place)| PathBuf::from(place))
                .collect()
        };
        match case {
            "ours" => {
                let said = build();
                assert_eq!(places(), BTreeSet::new());
                assert!(map.is_file() && graph.is_file() && compact.is_file());
                assert!(said.contains("map.html"), "it is named: {said}");
            }
            "foreign map" => {
                let said = build();
                assert_eq!(places(), BTreeSet::from([map.clone()]));
                assert!(said.contains("repo_map.json"), "it is named: {said}");
                assert!(!graph.exists() && !compact.exists());
                assert!(said.contains("code_graph.compact.json"), "{said}");
            }
            #[cfg(unix)]
            "linked directory" => {
                // Another checkout's, for all this one knows.
                let elsewhere = scratch("exported-elsewhere").join("graph");
                fs::rename(state.join("graph"), &elsewhere).unwrap();
                std::os::unix::fs::symlink(&elsewhere, state.join("graph")).unwrap();
                let said = build();
                assert!(graph.exists() && compact.exists(), "deleted through a link");
                assert!(said.contains("code_graph.json"), "it is named: {said}");
            }
            "new store" => {
                fs::remove_dir_all(state.join("codeintel")).unwrap();
                let said = build();
                assert_eq!(places(), BTreeSet::new());
                assert!(map.is_file() && graph.is_file() && compact.is_file());
                assert!(said.contains("map.html"), "it is named: {said}");
            }
            "none" => {
                build();
                assert!(!map.exists() && !graph.exists() && !compact.exists());
            }
            "no room" => {
                // A directory in the way of the file: it cannot be written.
                let kept = fs::read(&graph).unwrap();
                let parent = graph.parent().unwrap();
                let lock = |on| {
                    let mut mode = fs::metadata(parent).unwrap().permissions();
                    mode.set_readonly(on);
                    fs::set_permissions(parent, mode).unwrap();
                };
                lock(true);
                let said = build();
                lock(false);
                assert_eq!(fs::read(&graph).unwrap(), kept);
                assert!(said.contains("could not be written again"), "{said}");
                assert_eq!(older_text_pending(&root), true);
                build();
                assert_eq!(places(), BTreeSet::new());
            }
            _ => {
                let own = scratch("exported-store").join("devmap.sqlite");
                fs::copy(store_of(&root), &own).unwrap();
                let db = own.to_str().unwrap();
                succeed(&root, &["--db", db, "build"]);
                assert_eq!(places().len(), 3, "they are not that store's");
                continue;
            }
        }
        assert_eq!(older_text_pending(&root), false, "{case}");
        let _ = fs::remove_dir_all(&root);
    }
}

/// A worktree that takes over another one's index does not keep the files of
/// the one it had.
#[test]
fn a_seeded_worktree_keeps_no_export_of_its_own_earlier_index() {
    let root = scratch("seeded-exports");
    fs::write(root.join("app.py"), "def f():\n    return 1\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    succeed(&root, &["build", "--manifest"]);
    let graph = fs::read_to_string(root.join(".devmap/graph/code_graph.json")).unwrap();
    let old = graph.replacen('{', "{\"left\":\"qzseeded9k\",", 1);
    for stacked in [false, true] {
        let worktree = scratch("seeded-exports-worktree").join("w");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
            ],
        );
        let place = worktree.join(".devmap/graph");
        fs::create_dir_all(&place).unwrap();
        for name in ["code_graph.json", "code_graph.compact.json"] {
            fs::write(place.join(name), &old).unwrap();
        }
        let main = root.to_str().unwrap();
        if stacked {
            succeed(&worktree, &["seed", "--stacked", "--from", main]);
        } else {
            succeed(&worktree, &["build", "--seed-from", main]);
        }
        let left = found(&worktree.join(".devmap"), &["qzseeded9k".to_string()]);
        assert!(left.is_empty(), "stacked: {stacked}: {left:#?}");
        assert!(place.join("code_graph.json").is_file());
    }
    let _ = fs::remove_dir_all(&root);
}

/// A script waits for `false`, so an answer that does not know says `null`.
#[test]
fn a_status_that_does_not_know_says_so() {
    let root = scratch("status-null");
    fs::write(root.join("app.py"), "def f():\n    return 1\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    let unknown = |what: &str| {
        let status: Value = serde_json::from_str(&succeed(&root, &["status", "--json"])).unwrap();
        for field in ["older_text_pending", "older_text_waits_for"] {
            assert_eq!(status.get(field), Some(&Value::Null), "{what}: {status}");
        }
    };
    unknown("no store");
    succeed(&root, &["build"]);
    assert_eq!(older_text_pending(&root), false);
    Connection::open(store_of(&root))
        .unwrap()
        .pragma_update(None, "user_version", 45)
        .unwrap();
    unknown("a store of another schema");
    let _ = fs::remove_dir_all(&root);
}

/// Worktrees share one file of declarations read from other commits. No build
/// visits it, so its first user after a change empties it.
#[test]
fn the_shared_cache_of_declarations_is_emptied_too() {
    let (root, _) = project("shared-cache");
    fs::write(root.join("app.lua"), "function f() return 1 end\n").unwrap();
    git(&root, &["commit", "-qam", "y"]);
    let shared = root.join(".git/devmap/breaking-cache.sqlite");
    fs::create_dir_all(shared.parent().unwrap()).unwrap();
    let store = devmap_store::Store::open(&shared).unwrap();
    assert!(store
        .put_breaking_file_decls("app.lua", "0", "treesitter", "[\"qzshared9k\"]")
        .unwrap());
    drop(store);
    let words = ["qzshared9k".to_string()];
    let place = root.join(".git/devmap");
    let check = || {
        let worktree = scratch("shared-cache-worktree").join("w");
        git(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                worktree.to_str().unwrap(),
            ],
        );
        succeed(&worktree, &["build"]);
        succeed(
            &worktree,
            &[
                "breaking-check",
                "--base",
                "HEAD~1",
                "--head",
                "HEAD",
                "--json",
            ],
        );
    };
    check();
    assert!(!found(&place, &words).is_empty(), "a clean cache is kept");
    Connection::open(&shared)
        .unwrap()
        .pragma_update(None, "application_id", 0)
        .unwrap();
    check();
    let after = found(&place, &words);
    assert!(after.is_empty(), "the shared cache still holds {after:#?}");
    let _ = fs::remove_dir_all(&root);
}

/// In a file whose path says that it holds secrets, a statement that loads
/// something is stored as what it loads.
#[test]
fn an_import_in_a_secret_file_is_stored_without_its_arguments() {
    let root = scratch("secret-imports");
    fs::create_dir(root.join("secrets")).unwrap();
    let mut words = Vec::new();
    for (path, text) in IMPORTS {
        let (text, mut here) = filled(text);
        fs::write(root.join("secrets").join(path), text).unwrap();
        words.append(&mut here);
    }
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    succeed(&root, &["build", "--manifest"]);
    let stored = found(&root.join(".devmap"), &words);
    assert!(stored.is_empty(), "the store holds {stored:#?}");
    let _ = fs::remove_dir_all(&root);
}

/// The rows of `path`'s client calls, as one text each.
fn calls_of(root: &Path, path: &str) -> Vec<String> {
    let conn = Connection::open(store_of(root)).unwrap();
    let mut rows = conn
        .prepare(
            "SELECT s.url || ' ' || s.verb || ' ' || s.response_var || ' ' || s.keys_json
               FROM payload_route_sites s
               JOIN file_payloads f USING (payload_id) JOIN paths p ON p.id = f.file_id
              WHERE p.path = ?1 ORDER BY s.payload_id, s.ord_in_file",
        )
        .unwrap();
    let rows = rows.query_map([path], |row| row.get(0)).unwrap();
    rows.collect::<Result<_, _>>().unwrap()
}

/// Of a client call in a secret file only the place and the verb are stored: in
/// a new store, and by the first build on one that says more.
#[test]
fn a_call_in_a_secret_file_is_stored_without_its_texts() {
    const CALLS: &str = r#"export async function f() {
  const reply = await fetch("/api/@url@", { method: "@verb@" });
  use(reply["@quoted@"], reply['@single@'], reply.dotted);
  const { first, second: renamed } = await reply.json();
  return "const reply = fetch, const { @part@, b } = await";
}
export const g = (u) => fetch(u);
"#;
    let root = scratch("secret-calls");
    let (text, mut words) = filled(CALLS);
    fs::write(root.join(".gitignore"), ".devmap/\n").unwrap();
    for dir in ["secrets", "src"] {
        fs::create_dir(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("client.js"), &text).unwrap();
    }
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    succeed(&root, &["build", "--manifest"]);
    let ordinary = calls_of(&root, "src/client.js").join("\n").to_lowercase();
    for word in words.iter().map(String::as_str).chain(["dotted", "first"]) {
        assert!(ordinary.contains(word), "premise, {word}: {ordinary}");
    }
    let withheld = format!("{} ANY  []", devmap_extract::secret::WITHHELD_LITERAL_VALUE);
    assert_eq!(
        calls_of(&root, "secrets/client.js"),
        [withheld.as_str(), "   []"]
    );

    // A route states its verb in a string as well.
    let (route, verb) = filled("@app.route('/x', methods=['@routeverb@'])\ndef f(): pass\n");
    fs::write(root.join("secrets/routes.py"), route).unwrap();
    words.extend(verb);
    // Without the ordinary file, whose texts stay, nothing says them.
    fs::remove_file(root.join("src/client.js")).unwrap();
    for (older, mark) in [(148, 0), (current_extractor(), current_extractor())] {
        let planted = Connection::open(store_of(&root))
            .unwrap()
            .execute(
                "UPDATE payload_route_sites
                    SET url = CASE url WHEN '' THEN '' ELSE ?1 END,
                        verb = upper(?1), response_var = ?1, keys_json = json_array(?1)",
                [words.join("_")],
            )
            .unwrap();
        assert!(planted > 0);
        age_to(&root, older, mark);
        assert!(!found(&root.join(".devmap"), &words).is_empty());
        let more = format!("def more():\n    return {older}\n");
        fs::write(root.join("more.py"), more).unwrap();
        succeed(&root, &["build", "--manifest"]);
        assert_eq!(
            calls_of(&root, "secrets/client.js"),
            [withheld.as_str(), "   []"]
        );
        let after = found(&root.join(".devmap"), &words);
        assert!(after.is_empty(), "from {older}: {after:#?}");
    }
    let _ = fs::remove_dir_all(&root);
}

/// The body index is filled from the source itself, where no extraction rule
/// has been.
#[test]
fn a_credential_in_an_ordinary_file_is_not_a_search_term() {
    let root = scratch("credential");
    // Split, so that this file holds nothing a scanner takes for one.
    let credential = ["AKIA", "Q7XK2MNP4RSTUVW3"].concat();
    fs::write(root.join(".gitignore"), ".devmap/\n").unwrap();
    fs::write(
        root.join("app.py"),
        format!("def f():\n    plainword = \"{credential}\"\n    return plainword\n"),
    )
    .unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    succeed(&root, &["build", "--manifest"]);
    let state = root.join(".devmap");
    let after = found(&state, &[credential.to_lowercase()]);
    assert!(after.is_empty(), "{after:#?}");
    assert!(
        !found(&state, &["plainword".to_string()]).is_empty(),
        "the rest of the body is still indexed"
    );
    let _ = fs::remove_dir_all(&root);
}

/// The same wherever in a text it stands, and where a cut can fall into it. The
/// store is a new one: nothing is left for a clean-up to find.
#[test]
fn a_new_store_holds_no_credential_of_an_ordinary_file() {
    let root = scratch("credentials");
    // Split, so that this file holds nothing a scanner takes for one.
    let begin = ["AKIA", "Q7XK2MNP4"].concat();
    let mut count = 0u32;
    let mut next = || {
        count += 1;
        let digit = |place: u32| char::from(b'A' + (count / 26u32.pow(place) % 26) as u8);
        format!("{begin}{}{}{}RST4", digit(2), digit(1), digit(0))
    };
    let mut texts: Vec<String> = (0..130)
        .map(|padding| format!("\"{}{}\"", "x ".repeat(padding), "KEY"))
        .collect();
    texts.push(r#""say \"KEY\" now""#.to_string());
    texts.push(r#""\"KEY""#.to_string());
    texts.push(r#""id=KEY;next=KEY""#.to_string());
    type Function = fn(usize, &str) -> String;
    let languages: [(&str, &str, Function, &str); 4] = [
        (
            "py",
            "",
            |n, text| {
                format!("def f{n}():\n    # KEY\n    plainword = {text}\n    return g(plainword)\n")
            },
            "",
        ),
        (
            "rs",
            "",
            |n, text| {
                format!("fn f{n}() {{\n    // KEY\n    let plainword = {text};\n    g(plainword);\n}}\n")
            },
            "",
        ),
        (
            "ts",
            "",
            |n, text| {
                format!("async function f{n}() {{\n  // KEY\n  const plainword = {text};\n  g(plainword);\n  const r{n} = await fetch(\"/api/x\", {{ method: \"KEY\" }});\n  g(r{n}[\"KEY\"]);\n}}\n")
            },
            "",
        ),
        (
            "java",
            "class C {\n",
            |n, text| {
                format!("  void f{n}() {{\n    // KEY\n    String plainword = {text};\n    g(plainword);\n  }}\n")
            },
            "}\n",
        ),
    ];
    fs::write(root.join(".gitignore"), ".devmap/\n").unwrap();
    for (extension, open, function, close) in languages {
        let mut source = open.to_string();
        for (n, text) in texts.iter().enumerate() {
            let mut code = function(n, text);
            while let Some(at) = code.find("KEY") {
                code.replace_range(at..at + 3, &next());
            }
            source.push_str(&code);
        }
        source.push_str(close);
        fs::write(root.join(format!("app.{extension}")), source).unwrap();
    }
    git(&root, &["init", "-q"]);
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "x"]);
    succeed(&root, &["build", "--manifest"]);
    let state = root.join(".devmap");
    // All of them begin alike, so a part that a cut left is found as well.
    let after = found(&state, &[begin.to_lowercase()]);
    assert!(after.is_empty(), "{after:#?}");
    let bodies: i64 = Connection::open(store_of(&root))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM ask_body_fts_content WHERE c0 LIKE '%plainword%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(bodies >= 4 * 133, "every body is indexed: {bodies}");
    assert_eq!(calls_of(&root, "app.ts").len(), 133, "every call is stored");
    let _ = fs::remove_dir_all(&root);
}
