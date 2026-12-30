//! Schema 49 reads which symbols are test code out of the stored extractions.
//! An extraction it cannot read says nothing, and the upgrade must say so: a
//! symbol left at "not test code" by a check that did not run looks exactly
//! like one the check cleared.
//!
//! The remedy it names has to work too. A payload is reused by the digest of
//! its documents, so re-extracting an unchanged file used to land on the same
//! damaged row and keep its answer.

use crate::attack_dsr_quarantine_ownership::v45_shape;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const LIB: &str = "\
pub fn shipped(x: i32) -> i32 {
    x + 1
}

#[cfg(test)]
mod tests {
    fn inline_helper(x: i32) -> i32 {
        x + 2
    }
}
";

fn devmap(root: &Path, db: &Path, args: &[&str]) -> Output {
    let output = Command::new(env!("CARGO_BIN_EXE_devmap"))
        .current_dir(root)
        .env("DEVMAP_AUTOSPAWN", "0")
        .env("DEVMAP_NO_DAEMON", "1")
        .args(["--json", "--progress", "never", "--db"])
        .arg(db)
        .args(args)
        .output()
        .expect("run devmap");
    assert!(
        output.status.success(),
        "devmap {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// How many symbols `bloat` counts when it leaves test code out.
fn production_symbols(root: &Path, db: &Path) -> i64 {
    let answer: serde_json::Value =
        serde_json::from_slice(&devmap(root, db, &["bloat"]).stdout).unwrap();
    answer["total_symbols"].as_i64().expect("total_symbols")
}

/// A v48 store of two files, the document of `damaged` (when given) unreadable.
fn v48_store(label: &str, damaged: Option<&str>) -> (PathBuf, PathBuf) {
    let root = crate::testdir::create(label);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/lib.rs"), LIB).unwrap();
    std::fs::write(
        root.join("src/other.rs"),
        LIB.replace("shipped", "also_shipped"),
    )
    .unwrap();
    let db = root.join("devmap.sqlite");
    devmap(&root, &db, &["build", "."]);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(v45_shape::REDUCE_V49_TO_V48).unwrap();
    if let Some(path) = damaged {
        let changed = conn
            .execute(
                "UPDATE file_payloads SET extraction_json = x'deadbeef'
                  WHERE file_id = (SELECT id FROM paths WHERE path = ?1)",
                [path],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
    (root, db)
}

#[test]
fn an_unread_document_is_counted_named_and_repaired_by_a_full_build() {
    let (root, db) = v48_store("v49-unread", Some("src/other.rs"));
    let upgrade = devmap(&root, &db, &["repair", "--schema"]);
    let said = String::from_utf8_lossy(&upgrade.stderr).into_owned();
    assert!(
        said.contains("1 of 2 stored extractions could not be read")
            && said.contains("src/other.rs")
            && said.contains("devmap build --full"),
        "the upgrade must name what it could not check: {said}"
    );
    let unread = production_symbols(&root, &db);

    devmap(&root, &db, &["build", "--full", "."]);
    let repaired = production_symbols(&root, &db);
    assert!(
        repaired < unread,
        "a full build must stop counting the damaged file's test code: {unread} -> {repaired}"
    );
}

#[test]
fn a_store_read_in_full_says_nothing() {
    let (root, db) = v48_store("v49-read", None);
    let upgrade = devmap(&root, &db, &["repair", "--schema"]);
    let said = String::from_utf8_lossy(&upgrade.stderr);
    assert!(!said.contains("could not be read"), "{said}");
}
