//! Splits the freshness walk into its stages and prints instructions retired
//! and wall time for each: `walk_split <root> [rounds] [stage-prefix]`.
//!
//! macOS only: it reads the process's own instruction counter.

#[cfg(target_os = "macos")]
fn instructions() -> u64 {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a live `rusage_info_v4` and the flavor names that type.
    let rc = unsafe {
        libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V4,
            (&mut info as *mut libc::rusage_info_v4).cast(),
        )
    };
    assert_eq!(rc, 0, "proc_pid_rusage");
    info.ri_instructions
}

#[cfg(target_os = "macos")]
fn main() {
    use rayon::prelude::*;
    use std::path::{Path, PathBuf};
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().expect("root"))
        .canonicalize()
        .unwrap();
    let rounds: usize = args.next().map_or(3, |n| n.parse().unwrap());
    let only = args.next().unwrap_or_default();
    let stage = |name: &str, run: &mut dyn FnMut() -> usize| {
        if !name.starts_with(&only) {
            return;
        }
        let mut best = (u64::MAX, f64::MAX);
        let mut n = 0;
        for _ in 0..rounds {
            let (at, before) = (std::time::Instant::now(), instructions());
            n = run();
            let used = instructions() - before;
            best.0 = best.0.min(used);
            best.1 = best.1.min(at.elapsed().as_secs_f64() * 1e3);
        }
        println!(
            "{name:34} {:7.3} G {:8.1} ms  n={n}",
            best.0 as f64 / 1e9,
            best.1
        );
    };
    let scanned = devmap_extract::scan_tree_hashes_and_manifests(&root)
        .unwrap()
        .hashes;
    let mut known = devmap_extract::KnownHashes::default();
    for ((path, hash), identity) in scanned.hashes.iter().zip(&scanned.identities) {
        if let Some(identity) = identity {
            known.insert(path.clone(), *identity, *hash);
        }
    }
    let full = devmap_extract::scan_tree_hashes(&root).unwrap();
    let paths: Vec<PathBuf> = full.hashes.iter().map(|(p, _)| root.join(p)).collect();
    let bytes: Vec<Vec<u8>> = paths.iter().map(|p| std::fs::read(p).unwrap()).collect();
    println!(
        "sources {} bytes {}",
        paths.len(),
        bytes.iter().map(Vec::len).sum::<usize>()
    );
    stage("raw readdir walk (no rules)", &mut || {
        fn go(dir: &Path, n: &mut usize) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                *n += 1;
                if e.file_type().is_ok_and(|t| t.is_dir()) && e.file_name() != ".git" {
                    go(&e.path(), n);
                }
            }
        }
        let mut n = 0;
        go(&root, &mut n);
        n
    });
    stage("ignore walk, sequential", &mut || {
        devmap_extract::walk_builder(&root)
            .build()
            .flatten()
            .count()
    });
    stage("ignore walk, parallel", &mut || {
        let n = std::sync::atomic::AtomicUsize::new(0);
        devmap_extract::walk_builder(&root)
            .build_parallel()
            .run(|| {
                Box::new(|_| {
                    n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    ignore::WalkState::Continue
                })
            });
        n.into_inner()
    });
    stage("manifests only", &mut || {
        devmap_extract::collect_project_manifests(&root).unwrap();
        0
    });
    stage("lstat", &mut || {
        paths
            .par_iter()
            .filter(|p| std::fs::symlink_metadata(p).is_ok())
            .count()
    });
    stage("open+fstat+read", &mut || {
        paths
            .par_iter()
            .filter(|p| std::fs::read(p).is_ok())
            .count()
    });
    stage("fnv over bytes in memory", &mut || {
        bytes
            .par_iter()
            .filter(|b| devmap_extract::source_identity_bytes(b) != 0)
            .count()
    });
    stage("hash_source_streaming", &mut || {
        paths
            .par_iter()
            .filter(|p| devmap_extract::hash_source_streaming(p).is_ok())
            .count()
    });
    stage("scan hashes", &mut || {
        devmap_extract::scan_tree_hashes(&root)
            .unwrap()
            .hashes
            .len()
    });
    stage("scan hashes+manifests (whole)", &mut || {
        devmap_extract::scan_tree_hashes_and_manifests(&root)
            .unwrap()
            .hashes
            .hashes
            .len()
    });
    stage("whole, every identity known", &mut || {
        let options = devmap_extract::HashScanOptions {
            known: Some(&known),
            ..Default::default()
        };
        let scan = devmap_extract::scan_tree_hashes_and_manifests_with(&root, options).unwrap();
        scan.hashes.files_hashed
    });
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("walk_split reads the macOS per-process instruction counter");
}
