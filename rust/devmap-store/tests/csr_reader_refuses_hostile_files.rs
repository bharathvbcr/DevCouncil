//! The `.csr` reader trusts nothing it reads from the file.
//!
//! `CsrGraphReader` hands out slices built from offsets, counts and row
//! boundaries stored in the file. A corrupt, truncated or hostile file must be
//! refused when it is opened, never answered from: a count whose byte size
//! wraps `usize` or a row boundary past the edge array turns into a slice
//! outside the mapping, which is undefined behaviour and in practice a
//! segfault in a long-lived server.
//!
//! Every case below is a file the writer never produces. Version 2 added the
//! two sorted hash tables; they are checked against the node records at open
//! (bounds, alignment, order, counts, and that each entry is its node's hash),
//! so a table that disagrees with the records is refused, not searched.

use devmap_store::csr::{
    CsrGraphReader, CsrGraphWriter, CsrNodeRecord, CsrUnsupportedVersion, DC_GRAPH_VERSION,
};

/// Header field offsets (the `repr(C)` layout of `CsrHeader`).
const VERSION: usize = 8;
const FLAGS: usize = 12;
const NODE_COUNT: usize = 24;
const EDGE_COUNT: usize = 32;
const NODES_OFFSET: usize = 40;
const ROW_OFFSETS_OFFSET: usize = 48;
const COL_INDICES_OFFSET: usize = 56;
const ATTRIBUTES_OFFSET: usize = 64;
const NAME_INDEX_OFFSET: usize = 72;
const NAME_INDEX_COUNT: usize = 80;
const FILE_INDEX_OFFSET: usize = 88;
const FILE_INDEX_COUNT: usize = 96;
/// Byte offsets inside a 16-byte `CsrHashEntry` and a 32-byte node record.
const ENTRY_NODE: usize = 8;
const ENTRY_RESERVED: usize = 12;
const RECORD_NAME_HASH: usize = 16;

/// A small valid graph: 0 -> 1 -> 2, plus 0 -> 2.
fn valid() -> Vec<u8> {
    let mut writer = CsrGraphWriter::new(7);
    for _ in 0..3 {
        writer.add_node(CsrNodeRecord::default());
    }
    writer.add_edge(0, 1, 90);
    writer.add_edge(0, 2, 80);
    writer.add_edge(1, 2, 70);
    writer.build().unwrap()
}

/// A valid graph whose tables are not empty: five nodes, names 5, 5, 9, 0, 3
/// and files 4, 0, 4, 4, 8, so the name table is [(3,4), (5,0), (5,1), (9,2)]
/// and the file table [(4,0), (4,2), (4,3), (8,4)].
fn valid_hashed() -> Vec<u8> {
    let mut writer = CsrGraphWriter::new(7);
    for (name_hash, file_path_hash) in [(5, 4), (5, 0), (9, 4), (0, 4), (3, 8)] {
        writer.add_node(CsrNodeRecord {
            name_hash,
            file_path_hash,
            ..CsrNodeRecord::default()
        });
    }
    writer.add_edge(0, 1, 90);
    writer.add_edge(2, 4, 80);
    writer.build().unwrap()
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// Where entry `index` of the table whose offset is at header field `table`
/// starts.
fn entry_at(bytes: &[u8], table: usize, index: usize) -> usize {
    get_u64(bytes, table) as usize + index * 16
}

fn put_u64(bytes: &mut [u8], at: usize, value: u64) {
    bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn get_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn refused(bytes: Vec<u8>, why: &str) {
    match CsrGraphReader::from_bytes(bytes) {
        Ok(_) => panic!("{why}: the reader accepted a file it cannot safely read"),
        Err(error) => assert!(!error.to_string().is_empty(), "{why}: an empty reason"),
    }
}

/// Everything a caller can do with an accepted reader, which must not panic or
/// read outside the file: every node, every row, every attribute row, a walk.
fn exercise(reader: &CsrGraphReader) {
    for node in 0..reader.node_count().min(10_000) as u32 {
        let _ = reader.node(node);
        assert_eq!(
            reader.outgoing_edges(node).len(),
            reader.edge_attributes(node).len()
        );
        assert!(reader.outgoing_edges(node).len() <= reader.edge_count());
    }
    let _ = reader.bfs_reachability(0, 4);
    let _ = reader.outgoing_edges(u32::MAX);
}

#[test]
fn a_valid_file_is_accepted_and_answers() {
    let reader = CsrGraphReader::from_bytes(valid()).expect("the writer's own output");
    assert_eq!(reader.outgoing_edges(0), &[1, 2]);
    assert_eq!(reader.edge_attributes(0), &[90, 80]);
    exercise(&reader);
}

#[test]
fn every_truncation_of_a_valid_file_is_refused() {
    let whole = valid();
    for len in 0..whole.len() {
        let prefix = whole[..len].to_vec();
        match CsrGraphReader::from_bytes(prefix) {
            Err(_) => {}
            // The writer pads the last section to 8 bytes; a cut inside that
            // padding loses nothing the reader reads and is still the same graph.
            Ok(reader) => {
                assert_eq!(reader.edge_count(), 3, "cut at {len}");
                exercise(&reader);
            }
        }
    }
}

#[test]
fn counts_whose_byte_sizes_wrap_the_address_space_are_refused() {
    // 2^61 nodes * 32 bytes, (2^61 + 1) * 8 and 2^63 edges * 4 and * 2 all wrap
    // to a few bytes in 64-bit arithmetic, so a reader that multiplies without
    // checking sees four sections that "fit" and a graph of 2^61 nodes.
    let mut bytes = valid();
    put_u64(&mut bytes, NODE_COUNT, 1 << 61);
    put_u64(&mut bytes, EDGE_COUNT, 1 << 63);
    refused(bytes, "wrapping counts");
}

#[test]
fn offsets_near_the_top_of_the_address_space_are_refused() {
    for field in [
        NODES_OFFSET,
        ROW_OFFSETS_OFFSET,
        COL_INDICES_OFFSET,
        ATTRIBUTES_OFFSET,
        NAME_INDEX_OFFSET,
        FILE_INDEX_OFFSET,
    ] {
        let mut bytes = valid_hashed();
        put_u64(&mut bytes, field, u64::MAX - 3);
        refused(bytes, "an offset that overflows when added to a length");
    }
}

#[test]
fn offsets_past_the_end_of_the_file_are_refused() {
    for field in [
        NODES_OFFSET,
        ROW_OFFSETS_OFFSET,
        COL_INDICES_OFFSET,
        ATTRIBUTES_OFFSET,
        NAME_INDEX_OFFSET,
        FILE_INDEX_OFFSET,
    ] {
        let mut bytes = valid_hashed();
        let past = bytes.len() as u64 + 8;
        put_u64(&mut bytes, field, past);
        refused(bytes, "an offset past the end");
    }
}

#[test]
fn misaligned_section_offsets_are_refused() {
    for field in [
        NODES_OFFSET,
        ROW_OFFSETS_OFFSET,
        COL_INDICES_OFFSET,
        ATTRIBUTES_OFFSET,
        NAME_INDEX_OFFSET,
        FILE_INDEX_OFFSET,
    ] {
        let mut bytes = valid_hashed();
        let at = get_u64(&bytes, field) + 1;
        put_u64(&mut bytes, field, at);
        refused(bytes, "an offset that breaks the element alignment");
    }
}

#[test]
fn a_section_that_overlaps_the_header_is_refused() {
    let mut bytes = valid();
    put_u64(&mut bytes, NODES_OFFSET, 0);
    refused(bytes, "nodes starting inside the header");
}

#[test]
fn row_boundaries_that_decrease_are_refused() {
    // Row i's edges are col_indices[row[i]..row[i + 1]]; a decreasing pair makes
    // the length negative, which as `usize` is a slice of 2^64 elements.
    let mut bytes = valid();
    let rows = get_u64(&bytes, ROW_OFFSETS_OFFSET) as usize;
    put_u64(&mut bytes, rows + 8, 2);
    put_u64(&mut bytes, rows + 16, 1);
    refused(bytes, "decreasing row boundaries");
}

#[test]
fn row_boundaries_past_the_edge_array_are_refused() {
    let mut bytes = valid();
    let rows = get_u64(&bytes, ROW_OFFSETS_OFFSET) as usize;
    put_u64(&mut bytes, rows + 8, 1_000_000);
    put_u64(&mut bytes, rows + 16, 2_000_000);
    refused(bytes, "row boundaries beyond the edge count");
}

#[test]
fn row_boundaries_that_do_not_start_at_zero_or_end_at_the_edge_count_are_refused() {
    let rows_at = |bytes: &[u8]| get_u64(bytes, ROW_OFFSETS_OFFSET) as usize;

    let mut bytes = valid();
    let rows = rows_at(&bytes);
    put_u64(&mut bytes, rows, 1);
    refused(bytes, "first boundary not zero");

    let mut bytes = valid();
    let rows = rows_at(&bytes);
    let last = rows + 3 * 8;
    put_u64(&mut bytes, last, 2);
    refused(bytes, "last boundary short of the edge count");
}

#[test]
fn the_hashed_fixture_is_valid_and_answers() {
    let reader = CsrGraphReader::from_bytes(valid_hashed()).expect("the writer's own output");
    assert_eq!(reader.nodes_by_name_hash(5).collect::<Vec<_>>(), [0, 1]);
    assert_eq!(
        reader.nodes_by_file_path_hash(4).collect::<Vec<_>>(),
        [0, 2, 3]
    );
    assert_eq!(reader.name_hash_table().len(), 4);
    assert_eq!(reader.file_path_hash_table().len(), 4);
}

#[test]
fn a_flag_word_other_than_the_hash_table_flag_is_refused() {
    for flags in [0u32, 2, 3, u32::MAX] {
        let mut bytes = valid_hashed();
        put_u32(&mut bytes, FLAGS, flags);
        refused(bytes, "a flag word without exactly the hash-table bit");
    }
}

#[test]
fn a_hash_table_count_that_disagrees_with_the_records_is_refused() {
    for field in [NAME_INDEX_COUNT, FILE_INDEX_COUNT] {
        // One short: an entry the records say exists is missing.
        let mut bytes = valid_hashed();
        let count = get_u64(&bytes, field);
        put_u64(&mut bytes, field, count - 1);
        refused(bytes, "a table one entry short");
        // One long: the table runs into the bytes after it.
        let mut bytes = valid_hashed();
        put_u64(&mut bytes, field, count + 1);
        refused(bytes, "a table one entry long");
        // A count whose byte size wraps the address space.
        let mut bytes = valid_hashed();
        put_u64(&mut bytes, field, 1 << 60);
        refused(bytes, "a table count that wraps");
    }
}

#[test]
fn a_hash_table_over_the_header_is_refused() {
    for field in [NAME_INDEX_OFFSET, FILE_INDEX_OFFSET] {
        let mut bytes = valid_hashed();
        put_u64(&mut bytes, field, 0);
        refused(bytes, "a table inside the header");
    }
}

#[test]
fn an_unsorted_hash_table_is_refused() {
    for table in [NAME_INDEX_OFFSET, FILE_INDEX_OFFSET] {
        let mut bytes = valid_hashed();
        let (first, last) = (entry_at(&bytes, table, 0), entry_at(&bytes, table, 3));
        let a = bytes[first..first + 16].to_vec();
        let b = bytes[last..last + 16].to_vec();
        bytes[first..first + 16].copy_from_slice(&b);
        bytes[last..last + 16].copy_from_slice(&a);
        refused(bytes, "entries out of order");
    }
}

#[test]
fn a_duplicated_hash_table_entry_is_refused() {
    // Name table entries 1 and 2 are (5,0) and (5,1): make both (5,0). The
    // count still matches, but node 1 is no longer found by its name.
    let mut bytes = valid_hashed();
    let second = entry_at(&bytes, NAME_INDEX_OFFSET, 2);
    put_u32(&mut bytes, second + ENTRY_NODE, 0);
    refused(bytes, "a duplicated entry");
}

#[test]
fn a_hash_table_entry_naming_a_node_out_of_range_is_refused() {
    for table in [NAME_INDEX_OFFSET, FILE_INDEX_OFFSET] {
        for node in [5u32, u32::MAX] {
            let mut bytes = valid_hashed();
            let last = entry_at(&bytes, table, 3);
            put_u32(&mut bytes, last + ENTRY_NODE, node);
            refused(bytes, "an entry past the node records");
        }
    }
}

#[test]
fn a_hash_table_entry_that_is_not_its_nodes_hash_is_refused() {
    for table in [NAME_INDEX_OFFSET, FILE_INDEX_OFFSET] {
        // Sorted and in range, but the hash is not the node's.
        let mut bytes = valid_hashed();
        let last = entry_at(&bytes, table, 3);
        put_u64(&mut bytes, last, 1_000);
        refused(bytes, "an entry with another hash");
        // A zero hash at the front, where "no hash" would sort.
        let mut bytes = valid_hashed();
        let first = entry_at(&bytes, table, 0);
        put_u64(&mut bytes, first, 0);
        refused(bytes, "an entry with a zero hash");
        // The reserved word is not zero.
        let mut bytes = valid_hashed();
        put_u32(&mut bytes, first + ENTRY_RESERVED, 1);
        refused(bytes, "an entry with a non-zero reserved word");
    }
}

#[test]
fn a_node_record_that_disagrees_with_its_table_is_refused() {
    // Node 4's name hash 3 -> 4: its table entry (3,4) no longer matches.
    let mut bytes = valid_hashed();
    let record = get_u64(&bytes, NODES_OFFSET) as usize + 4 * 32;
    put_u64(&mut bytes, record + RECORD_NAME_HASH, 4);
    refused(bytes, "a record whose name hash the table does not hold");
    // Node 3 gains a name hash: the table now lacks an entry for it.
    let mut bytes = valid_hashed();
    let record = get_u64(&bytes, NODES_OFFSET) as usize + 3 * 32;
    put_u64(&mut bytes, record + RECORD_NAME_HASH, 7);
    refused(bytes, "a record with a hash the table does not list");
}

#[test]
fn a_version_1_file_is_refused_with_the_typed_error() {
    let mut bytes = valid_hashed();
    put_u32(&mut bytes, VERSION, 1);
    let error = match CsrGraphReader::from_bytes(bytes) {
        Ok(_) => panic!("a version 1 file was read"),
        Err(error) => error,
    };
    let typed = error
        .downcast_ref::<CsrUnsupportedVersion>()
        .expect("the refusal is typed so callers can rebuild");
    assert_eq!((typed.found, typed.supported), (1, DC_GRAPH_VERSION));
}

#[test]
fn an_unknown_version_or_magic_is_refused() {
    let mut bytes = valid();
    bytes[VERSION] = 9;
    refused(bytes, "unknown version");
    let mut bytes = valid();
    bytes[0] ^= 0xFF;
    refused(bytes, "bad magic");
}

#[test]
fn an_empty_or_header_sized_file_is_refused_on_disk_too() {
    let dir = std::env::temp_dir().join(format!("devmap-csr-hostile-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let empty = dir.join("empty.csr");
    std::fs::write(&empty, b"").unwrap();
    assert!(CsrGraphReader::open_mmap(&empty).is_err());
    let short = dir.join("short.csr");
    std::fs::write(&short, &valid()[..40]).unwrap();
    assert!(CsrGraphReader::open_mmap(&short).is_err());
    let hostile = dir.join("hostile.csr");
    let mut bytes = valid();
    put_u64(&mut bytes, NODE_COUNT, 1 << 61);
    put_u64(&mut bytes, EDGE_COUNT, 1 << 63);
    std::fs::write(&hostile, &bytes).unwrap();
    assert!(CsrGraphReader::open_mmap(&hostile).is_err());
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Deterministic mutation sweep: overwrite each header byte and a spread of
/// table bytes with several values. Whatever the reader decides, an accepted
/// file must be fully readable. Before the fix this aborts the test process.
#[test]
fn mutated_files_are_either_refused_or_fully_readable() {
    for whole in [valid(), valid_hashed()] {
        mutate_and_exercise(whole);
    }
}

fn mutate_and_exercise(whole: Vec<u8>) {
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for position in 0..whole.len() {
        for value in [0x00, 0x01, 0x7F, 0x80, 0xFF, (next() & 0xFF) as u8] {
            let mut bytes = whole.clone();
            bytes[position] = value;
            if let Ok(reader) = CsrGraphReader::from_bytes(bytes) {
                exercise(&reader);
            }
        }
    }
    for _ in 0..4_000 {
        let mut bytes = whole.clone();
        for _ in 0..3 {
            let at = (next() as usize) % bytes.len();
            bytes[at] = (next() & 0xFF) as u8;
        }
        if let Ok(reader) = CsrGraphReader::from_bytes(bytes) {
            exercise(&reader);
        }
    }
}
