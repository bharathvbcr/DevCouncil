//! The warm state's memory limit is compared with a computed size. This holds
//! that size to what the allocator really gets back when the state is dropped.
//!
//! **Its own test binary, with one test that runs by default.** The measurement
//! is the process's live heap, so a second test on another thread would land in
//! it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use devmap_serve::{Daemon, DaemonBuildRequest};
use devmap_store::Store;

static LIVE: AtomicUsize = AtomicUsize::new(0);

struct LiveBytes;

unsafe impl GlobalAlloc for LiveBytes {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc(layout);
        if !pointer.is_null() {
            LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        System.dealloc(pointer, layout);
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let grown = System.realloc(pointer, layout, new_size);
        if !grown.is_null() {
            LIVE.fetch_add(new_size, Ordering::Relaxed);
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        grown
    }
}

#[global_allocator]
static GLOBAL: LiveBytes = LiveBytes;

/// The count may be this far under or over the bytes really held. Under it
/// lets the state pass a limit it is over; far over it throws away a state that
/// fits. Set before the count was corrected.
const LOWEST: f64 = 0.90;
const HIGHEST: f64 = 1.50;

fn freed_by<T>(value: T) -> usize {
    let before = LIVE.load(Ordering::SeqCst);
    drop(value);
    before.saturating_sub(LIVE.load(Ordering::SeqCst))
}

/// The state kept after a full build, and after an update that started from it
/// and so also holds the results it reused. Each as `counted / held`.
fn ratios(root: &Path, db: &Path, edited: &Path) -> [f64; 2] {
    let daemon = Daemon::new(Store::open(db).unwrap(), root.to_path_buf())
        .with_warm_state_memory_cap(usize::MAX);
    let build = |full| {
        daemon
            .run_incremental_build(DaemonBuildRequest { full })
            .unwrap();
    };
    build(true);
    let after_full_build = counted_over_held(&daemon, root, db);
    build(true);
    let mut text = std::fs::read_to_string(edited).unwrap();
    text.push('\n');
    std::fs::write(edited, text).unwrap();
    build(false);
    [after_full_build, counted_over_held(&daemon, root, db)]
}

/// Drop the kept state part by part and compare the bytes with its count.
fn counted_over_held(daemon: &Daemon, root: &Path, db: &Path) -> f64 {
    let counted = daemon.warm_cache().stats().estimated_bytes;
    assert_eq!(daemon.warm_cache().stats().entries, 1, "nothing was kept");
    let generation = Store::open(db)
        .unwrap()
        .latest_generation_id()
        .unwrap()
        .unwrap();
    let entry = daemon
        .warm_cache()
        .take_matching(root, generation)
        .expect("the state of the generation just built");
    let mut total = 0;
    let mut part = |name: &str, bytes: usize| {
        total += bytes;
        println!("PART {name:16} {:>10} KiB", bytes >> 10);
    };
    let sources = entry
        .extractions
        .iter()
        .filter(|e| e.source_code.is_some())
        .count();
    println!(
        "files {} with source text {sources}",
        entry.extractions.len()
    );
    part("extractions", freed_by(entry.extractions));
    part("resolver", freed_by(entry.resolver));
    part("resolution", freed_by(entry.resolution));
    part("reused files", freed_by(entry.reused_files));
    part("analysis", freed_by(entry.analysis));
    part("architecture", freed_by(entry.architecture));
    part("graph intel", freed_by(entry.precomputed_intel));
    part("symbol sizes", freed_by(entry.symbol_sizes));
    part("manifests", freed_by(entry.project_manifests));
    println!(
        "counted {} KiB, held {} KiB, ratio {:.3}",
        counted >> 10,
        total >> 10,
        counted as f64 / total as f64
    );
    counted as f64 / total as f64
}

fn assert_close(ratios: [f64; 2]) {
    assert!(
        ratios.iter().all(|r| (LOWEST..=HIGHEST).contains(r)),
        "the limit is compared with this share of the bytes really held, after a \
         full build and after an update: {ratios:.2?}"
    );
}

fn scratch(label: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("devmap-warm-limit-{label}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("repo")).unwrap();
    dir.canonicalize().unwrap()
}

#[test]
fn the_counted_size_is_the_size_really_held() {
    let dir = scratch("small");
    let root = dir.join("repo");
    for file in 0..40 {
        let (mut rust, mut python, mut script) = (String::new(), String::new(), String::new());
        for item in 0..25 {
            let next = (file + 1) % 40;
            writeln!(
                rust,
                "/// Adds the depot's stock.\npub fn depot_stock_{file}_{item}(count: usize) -> usize {{\n    let held = depot_stock_{next}_{item}(count);\n    held.saturating_add(warehouse::missing_helper_{item}(count))\n}}\n"
            )
            .unwrap();
            writeln!(
                python,
                "def parcel_route_{file}_{item}(address):\n    \"\"\"Where a parcel goes.\"\"\"\n    label = format_label_{item}(address)\n    return parcel_route_{next}_{item}(label)\n"
            )
            .unwrap();
            writeln!(
                script,
                "export function invoiceTotal{file}x{item}(rows) {{\n  const sum = rows.map((row) => row.amount);\n  return invoiceTotal{next}x{item}(sum);\n}}\n"
            )
            .unwrap();
        }
        std::fs::write(root.join(format!("depot_{file}.rs")), rust).unwrap();
        std::fs::write(root.join(format!("parcel_{file}.py")), python).unwrap();
        std::fs::write(root.join(format!("invoice_{file}.ts")), script).unwrap();
    }
    let distinct = ratios(&root, &dir.join("devmap.sqlite"), &root.join("depot_7.rs"));
    std::fs::remove_dir_all(&dir).unwrap();
    assert_close(distinct);

    // Names that many files declare: every call of one shares its list of
    // candidates, which was counted again for each call.
    let dir = scratch("shared");
    let root = dir.join("repo");
    for file in 0..100 {
        let mut python = String::new();
        for name in 0..10 {
            writeln!(
                python,
                "def weigh_parcel_{name}(parcel):\n    return parcel\n"
            )
            .unwrap();
        }
        std::fs::write(root.join(format!("scale_{file}.py")), python).unwrap();
    }
    for file in 0..20 {
        let mut python = String::new();
        for caller in 0..100 {
            writeln!(
                python,
                "def dispatch_{file}_{caller}(parcel):\n    return weigh_parcel_{}(parcel)\n",
                caller % 10
            )
            .unwrap();
        }
        std::fs::write(root.join(format!("dispatch_{file}.py")), python).unwrap();
    }
    let shared = ratios(
        &root,
        &dir.join("devmap.sqlite"),
        &root.join("dispatch_7.py"),
    );
    std::fs::remove_dir_all(&dir).unwrap();
    assert_close(shared);
}

/// The same check on a copy of a real repository, whose file is edited:
/// `DEVMAP_WARM_LIMIT_REPO=<path> DEVMAP_WARM_LIMIT_EDIT=<file> cargo test --release -p devmap-serve \
///  --test warm_state_limit_counts_real_memory -- --ignored --nocapture`.
#[test]
#[ignore = "needs DEVMAP_WARM_LIMIT_REPO, DEVMAP_WARM_LIMIT_EDIT and gigabytes of memory"]
fn the_counted_size_is_the_size_really_held_for_a_repository() {
    let root = PathBuf::from(std::env::var_os("DEVMAP_WARM_LIMIT_REPO").expect("a repository"))
        .canonicalize()
        .unwrap();
    let dir = scratch("repository");
    let started = Instant::now();
    let edited = root.join(std::env::var_os("DEVMAP_WARM_LIMIT_EDIT").expect("a file to edit"));
    let ratios = ratios(&root, &dir.join("devmap.sqlite"), &edited);
    println!("took {:.1} s", started.elapsed().as_secs_f64());
    std::fs::remove_dir_all(&dir).unwrap();
    assert_close(ratios);
}
