#![cfg(unix)]

//! A version 1 CSR sidecar (written before the format carried its hash
//! tables) is refused when it is opened, and every path that opens a sidecar
//! rebuilds it from the store instead of failing the caller or answering from
//! the old file.
//!
//! The version 1 files here are made the way the previous release wrote them:
//! the same header prefix and sections, version 1, no flags, nothing after the
//! attribute array. Only the public API of both releases is used, so these
//! tests run unchanged against the code before the version bump (where they
//! fail: it accepted the file as current).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use devmap_analyze::analyze;
use devmap_extract::extract_tree_with_report;
use devmap_resolve::Resolver;
use devmap_store::csr::{CsrGraphReader, CsrGraphWriter, CsrNodeRecord, DC_GRAPH_VERSION};
use devmap_store::seed::{
    copy_donor_csr_checked, csr_generation_of_open_file, stage_donor_csr, DonorCsr,
};
use devmap_store::{GenerationWriteOpts, Store};

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "devmap-csr-v1-{label}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// An on-disk store at `<scratch>/devmap.sqlite` holding one real generation.
fn indexed_store(scratch: &Scratch) -> (Store, PathBuf, u32) {
    let tree = scratch.path().join("tree");
    fs::create_dir_all(tree.join("src")).unwrap();
    fs::write(
        tree.join("src/a.py"),
        "def alpha():\n    return beta()\n\n\ndef beta():\n    return 1\n",
    )
    .unwrap();
    let (files, _report) = extract_tree_with_report(&tree).unwrap();
    assert!(
        !files.is_empty(),
        "fixture precondition: a file was indexed"
    );
    let mut resolver = Resolver::new();
    resolver.index_extractions(&files);
    let resolution = resolver.resolve_all(&files).unwrap();
    let analysis = analyze(&files, &resolution);
    let db = scratch.path().join("devmap.sqlite");
    let store = Store::open(&db).unwrap();
    let generation = store
        .save_generation_with_metadata(
            &files,
            &resolution,
            &analysis,
            GenerationWriteOpts {
                repo_root: Some(tree.to_string_lossy().into_owned()),
                ..GenerationWriteOpts::default()
            },
            "cafebabe1234",
        )
        .unwrap();
    (store, db, generation)
}

fn csr_of(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".csr");
    PathBuf::from(name)
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn version_of(path: &Path) -> u32 {
    let bytes = fs::read(path).unwrap();
    u32::from_le_bytes(bytes[8..12].try_into().unwrap())
}

/// Rewrite the CSR at `path` into the version 1 layout: version 1, flags 0,
/// the header past its first 72 bytes zeroed, and the file cut after the
/// attribute array (8-aligned), where version 1 ended.
fn downgrade_to_v1(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    let edges = u64_at(&bytes, 32) as usize;
    let attributes_offset = u64_at(&bytes, 64) as usize;
    let end = (attributes_offset + edges * 2 + 7) & !7;
    bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&0u32.to_le_bytes());
    bytes[72..128].fill(0);
    bytes.truncate(end);
    fs::write(path, bytes).unwrap();
}

fn write_v1_csr(path: &Path, generation: u64) {
    let mut writer = CsrGraphWriter::new(generation);
    writer.add_node(CsrNodeRecord {
        name_hash: 11,
        file_path_hash: 22,
        ..CsrNodeRecord::default()
    });
    writer.add_node(CsrNodeRecord::default());
    writer.add_edge(0, 1, 5);
    writer.write_to_file(path).unwrap();
    downgrade_to_v1(path);
}

#[test]
fn a_version_1_file_is_refused_when_opened() {
    let scratch = Scratch::new("refused");
    let path = scratch.path().join("old.csr");
    write_v1_csr(&path, 3);
    assert_eq!(
        version_of(&path),
        1,
        "fixture precondition: a version 1 file"
    );
    let error = match CsrGraphReader::open_mmap(&path) {
        Ok(_) => panic!("a version 1 CSR was mapped and would be answered from"),
        Err(error) => format!("{error:#}"),
    };
    assert!(
        error.contains("Unsupported CSR graph version: 1"),
        "the refusal names the version: {error}"
    );
    let bytes = fs::read(&path).unwrap();
    assert!(CsrGraphReader::from_bytes(bytes).is_err());
}

#[test]
fn the_generation_of_a_version_1_file_is_not_read_as_current() {
    let scratch = Scratch::new("stamp");
    let path = scratch.path().join("old.csr");
    write_v1_csr(&path, 3);
    let file = fs::File::open(&path).unwrap();
    assert!(
        csr_generation_of_open_file(&file).is_err(),
        "a version 1 sidecar's generation stamp was accepted as a current file's"
    );
}

#[test]
fn open_latest_rebuilds_a_version_1_sidecar_from_the_store() {
    let scratch = Scratch::new("rebuild");
    let (store, db, generation) = indexed_store(&scratch);
    let csr = store.write_latest_csr_sidecar_strict().unwrap().unwrap();
    assert_eq!(csr, csr_of(&db));
    let fresh_nodes = CsrGraphReader::open_mmap(&csr).unwrap().node_count();
    downgrade_to_v1(&csr);

    let reader = store
        .open_latest_csr_sidecar()
        .expect("a version 1 sidecar must not fail the query")
        .expect("a store with a generation has a graph");
    assert_eq!(reader.generation(), u64::from(generation));
    assert_eq!(reader.node_count(), fresh_nodes);
    assert_ne!(
        version_of(&csr),
        1,
        "the version 1 sidecar was left in place"
    );
    assert_eq!(version_of(&csr), DC_GRAPH_VERSION);
    let reopened = CsrGraphReader::open_mmap(&csr).expect("the rebuilt sidecar opens");
    assert_eq!(reopened.generation(), u64::from(generation));
}

#[test]
fn a_read_only_store_answers_from_the_store_and_leaves_a_version_1_sidecar_alone() {
    let scratch = Scratch::new("readonly");
    let (store, db, generation) = indexed_store(&scratch);
    let csr = store.write_latest_csr_sidecar_strict().unwrap().unwrap();
    drop(store);
    downgrade_to_v1(&csr);
    let before = fs::read(&csr).unwrap();

    let store = Store::open_read_only(&db).unwrap();
    let reader = store
        .open_latest_csr_sidecar()
        .expect("a version 1 sidecar must not fail a read-only query")
        .expect("a store with a generation has a graph");
    assert_eq!(reader.generation(), u64::from(generation));
    assert_eq!(
        fs::read(&csr).unwrap(),
        before,
        "a read-only store wrote its sidecar"
    );
    // The answer did not come from the version 1 file: it is still refused.
    assert!(CsrGraphReader::open_mmap(&csr).is_err());
}

#[test]
fn a_version_1_donor_csr_is_rejected_and_staging_writes_a_current_one() {
    let scratch = Scratch::new("donor");
    let (store, db, generation) = indexed_store(&scratch);
    let donor = scratch.path().join("donor.csr");
    let staged = csr_of(&db);
    store.write_latest_csr_sidecar_strict().unwrap();
    fs::rename(&staged, &donor).unwrap();
    downgrade_to_v1(&donor);

    let outcome = copy_donor_csr_checked(&donor, &staged, generation).unwrap();
    assert!(
        matches!(outcome, DonorCsr::Rejected { .. }),
        "a version 1 donor CSR was kept: {outcome:?}"
    );
    assert!(!staged.exists(), "the rejected copy was left in place");

    let outcome = stage_donor_csr(&store, &donor, &db).unwrap();
    assert!(matches!(outcome, DonorCsr::Rejected { .. }), "{outcome:?}");
    assert_eq!(version_of(&staged), DC_GRAPH_VERSION);
    assert_eq!(
        CsrGraphReader::open_mmap(&staged).unwrap().generation(),
        u64::from(generation)
    );
}
