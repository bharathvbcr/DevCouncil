//! Helpers shared by the integration tests that drive the real `dcstore`
//! binary.
//!
//! These lived as private functions in `boundary.rs` until a second suite
//! needed them. Copying them would have made the process boundary's test
//! harness something each suite maintains its own version of, and the first
//! divergence — a different temp-directory policy, a different definition of
//! "seeded" — would be invisible until two suites disagreed about a failure.

// Each suite compiles its own copy of this module and uses a subset of it.
// The allow stays on this module. An outer `#[allow(dead_code)]` on
// `mod support` is the same attribute again, and rustc rejects the duplicate.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

const DCSTORE: &str = env!("CARGO_BIN_EXE_dcstore");

/// The legacy `tasks` table exactly as schema 9 created it, for the suites that
/// build a pre-retirement store by hand.
pub const LEGACY_TASKS: &str = "CREATE TABLE tasks (
    id VARCHAR NOT NULL, title VARCHAR NOT NULL, description VARCHAR NOT NULL,
    requirement_ids_json VARCHAR NOT NULL DEFAULT '[]',
    acceptance_criterion_ids_json VARCHAR NOT NULL DEFAULT '[]',
    planned_files_json VARCHAR NOT NULL DEFAULT '[]',
    expected_tests_json VARCHAR NOT NULL DEFAULT '[]',
    allowed_commands_json VARCHAR NOT NULL DEFAULT '[]',
    forbidden_changes_json VARCHAR NOT NULL DEFAULT '[]',
    status VARCHAR NOT NULL DEFAULT 'planned', difficulty VARCHAR,
    agent_appended_expected_tests_json VARCHAR NOT NULL DEFAULT '[]',
    agent_appended_allowed_commands_json VARCHAR NOT NULL DEFAULT '[]',
    priority VARCHAR,
    agent_appended_planned_files_json VARCHAR NOT NULL DEFAULT '[]',
    PRIMARY KEY (id));";

/// A directory of this test's own, named for the process and the case, so
/// concurrent tests never share a database.
pub fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dc-store-test-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the test directory");
    dir
}

pub struct Reply {
    pub stdout: String,
    pub code: i32,
}

pub fn dcstore(db: &Path, args: &[&str]) -> Reply {
    let out = Command::new(DCSTORE)
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .expect("run dcstore");
    Reply {
        stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
        code: out.status.code().unwrap_or(-1),
    }
}

/// A store the other cases can talk to, created the way any writing command
/// creates one.
pub fn seeded(name: &str) -> PathBuf {
    let db = temp_dir(name).join("state.sqlite");
    let reply = dcstore(&db, &["local-repository"]);
    assert_eq!(reply.code, 0, "seeding the store: {}", reply.stdout);
    db
}

/// The `items.put` request that makes one task: a workbench item of this
/// repository, with the status and scope object a test names. Items are the
/// only way a task comes to exist now, so every suite plants through here.
pub fn item_request(id: &str, status: &str, scope: &str) -> String {
    format!(
        r#"{{"request_id":"plant-{id}","id":"{id}","expected_revision":0,"title":"planted {id}","status":"{status}","repository_ids":["this-repo"],"primary_repository_id":"this-repo","scope":{scope}}}"#
    )
}

/// Plants a task through an open store handle.
pub fn plant(store: &dc_store::Store, id: &str, status: &str, scope: &str) {
    store.ensure_local_repository().expect("local repository");
    store
        .workbench_request("items.put", &item_request(id, status, scope))
        .unwrap_or_else(|e| panic!("planting {id}: {e}"));
}

/// Plants a task the way an operator does, through the `dcstore` binary.
pub fn plant_db(db: &Path, id: &str, status: &str, scope: &str) {
    let repo = dcstore(db, &["local-repository"]);
    assert_eq!(repo.code, 0, "local repository: {}", repo.stdout);
    let reply = dcstore(
        db,
        &[
            "work",
            "--method",
            "items.put",
            "--input",
            &item_request(id, status, scope),
        ],
    );
    assert!(
        reply.stdout.contains("\"ok\":true"),
        "planting {id}: {}",
        reply.stdout
    );
}

/// A resolved directory under the system temp dir, shared by every suite in the
/// process, standing in for the checkouts the workbench fixtures name. `runs`
/// resolves checkout paths and refuses one that is not a directory, so a
/// fictional `/checkout` cannot stand in for a real one.
pub fn checkout_root() -> &'static str {
    static ROOT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let path = std::env::temp_dir().join("dc-store-fixture-checkouts");
        std::fs::create_dir_all(&path).unwrap();
        // Unix resolves symlinks (macOS `/var` is `/private/var`) so the stored
        // value equals what the fixtures supply. Windows keeps the plain temp
        // path rather than a `\\?\` verbatim one, with forward slashes so it
        // embeds in JSON strings; the store resolves it either way.
        if cfg!(windows) {
            path.to_str()
                .expect("temp paths are unicode")
                .replace('\\', "/")
        } else {
            std::fs::canonicalize(&path)
                .unwrap()
                .to_str()
                .expect("temp paths are unicode")
                .to_owned()
        }
    })
}

/// A fixture checkout `name` under [`checkout_root`], with its `.git`
/// directory created, as the path the fixtures use for `cwd`, `git_dir` and
/// `local:` identity keys.
pub fn checkout_dir(name: &str) -> String {
    let path = format!("{}/{name}", checkout_root());
    std::fs::create_dir_all(format!("{path}/.git")).unwrap();
    path
}

/// Rewrites the fixture checkouts `/checkout`, `/worktrees`, `/moved`,
/// `/clone` and `/tmp` (JSON string values and `local:` identity keys,
/// escaped or not) to directories under [`checkout_root`] and creates each
/// one. A fixture that names none of those prefixes passes through unchanged.
pub fn real_checkouts(input: &str) -> String {
    let root = checkout_root();
    // The root can itself start with a fixture prefix (on Linux it is
    // `/tmp/dc-store-fixture-checkouts`, under `/tmp`), so every path already
    // under it is held aside while the prefixes are rewritten: none is
    // rewritten twice into a directory nobody created.
    const HELD: &str = "\u{0}checkout-root\u{0}";
    let mut out = input.replace(root, HELD);
    for name in ["checkout", "worktrees", "moved", "clone", "tmp"] {
        for lead in ["\"", "local:"] {
            out = out.replace(&format!("{lead}/{name}"), &format!("{lead}{HELD}/{name}"));
        }
    }
    for lead in ["\"", "local:"] {
        out = out.replace(&format!("{lead}C:/tmp"), &format!("{lead}{HELD}/tmp"));
    }
    let out = out.replace(HELD, root);
    let mut rest = out.as_str();
    while let Some(at) = rest.find(root) {
        rest = &rest[at..];
        let end = rest.find(['"', '\\']).unwrap_or(rest.len());
        std::fs::create_dir_all(&rest[..end]).unwrap();
        rest = &rest[end..];
    }
    out
}
