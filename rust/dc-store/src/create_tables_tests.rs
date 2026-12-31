//! Creating a store is one commit. A write-ahead log holds a 32-byte header and
//! then frames, each a 24-byte header and one page; the second word of a frame
//! header is not zero only on the last frame of a commit.

use super::*;

fn commits(wal: &std::path::Path) -> usize {
    let log = std::fs::read(wal).unwrap();
    let word = |at: usize| u32::from_be_bytes(log[at..at + 4].try_into().unwrap());
    let page = word(8) as usize;
    (32..log.len())
        .step_by(24 + page)
        .filter(|&frame| word(frame + 4) != 0)
        .count()
}

#[test]
fn a_new_store_gets_its_tables_in_one_commit() {
    let dir = std::env::temp_dir().join(format!("dc-store-create-tables-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let conn = Connection::open(dir.join("s.db")).unwrap();
    ensure_wal(&conn).unwrap();
    create_tables(&conn).unwrap();
    let wal = dir.join("s.db-wal");
    assert_eq!(commits(&wal), 1);

    // Doing it again creates nothing, and does not wait for the write lock.
    let other = Connection::open(dir.join("s.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    create_tables(&conn).unwrap();
    assert_eq!(commits(&wal), 1);

    drop((conn, other));
    std::fs::remove_dir_all(&dir).unwrap();
}
