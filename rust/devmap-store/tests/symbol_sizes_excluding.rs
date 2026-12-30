use std::collections::HashSet;

use devmap_analyze::analyze;
use devmap_extract::extract_file;
use devmap_resolve::Resolver;
use devmap_store::Store;

#[test]
fn latest_symbol_sizes_excluding_omits_excluded_paths_and_their_unrecognized_kinds() {
    let dir = std::env::temp_dir().join(format!(
        "devmap-store-symbol-sizes-excluding-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let db_path = dir.join("devmap.sqlite");
    let store = Store::open(&db_path).expect("open store");

    let exts = vec![
        extract_file("keep.py", "def kept():\n    return 1\n"),
        extract_file("drop_me.py", "def dropped():\n    return 2\n"),
    ];
    let mut resolver = Resolver::new();
    resolver.index_extractions(&exts);
    let res = resolver.resolve_all(&exts).expect("resolve");
    let analysis = analyze(&exts, &res);
    store
        .save_generation(&exts, &res, &analysis)
        .expect("save generation");

    // Simulate a future binary's unrecognized symbol kind in `drop_me.py`
    // alongside a recognized symbol in `keep.py`.
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        let updated = conn
            .execute(
                "UPDATE node_rows
                 SET kind = 'FutureUnknownKind'
                 WHERE name_id = (SELECT id FROM symbol_texts WHERE text = 'dropped')",
                [],
            )
            .expect("update node_rows kind");
        assert_eq!(updated, 1);
    }

    let reopened = Store::open(&db_path).expect("reopen store");
    let (all_records, all_unrecognized) =
        reopened.latest_symbol_sizes().expect("latest_symbol_sizes");
    assert!(all_records
        .iter()
        .any(|r| r.file_path == "keep.py" && r.symbol_name == "kept"));
    assert_eq!(all_unrecognized, 1);

    let excluded: HashSet<&str> = ["drop_me.py"].into_iter().collect();
    let (filtered_records, filtered_unrecognized) = reopened
        .latest_symbol_sizes_excluding(&excluded)
        .expect("latest_symbol_sizes_excluding");
    assert!(!filtered_records.is_empty());
    assert!(
        filtered_records.iter().all(|r| r.file_path == "keep.py"),
        "excluded path must not appear in filtered records: {filtered_records:?}"
    );
    assert_eq!(
        filtered_unrecognized, 0,
        "excluded path's unrecognized symbol kind must not be counted"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
