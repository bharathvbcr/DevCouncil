//! Measures one drain of a large batch of queued paths: what the daemon pays
//! when a checkout, a codegen run or a connect-time sweep queues thousands of
//! files at once.
//!
//! Run:
//! ```text
//! git ls-files > /tmp/manifest.txt
//! cargo run --release --example drain_bench -p devmap-serve -- \
//!   [--delete] <paths> <scratch_dir> [/tmp/manifest.txt <checkout_root>]
//! ```
//!
//! # What is measured
//!
//! A fresh fixture under `<scratch_dir>`, seeded with one full generation (not
//! timed); then every chosen file is edited (with `--delete`, removed), every
//! path queued, and the time until the queue is empty is printed as
//! `files=… drained=… ms=…`.
//!
//! Without a manifest the fixture is synthetic: `<paths>` Python files, twenty
//! to a directory, three levels deep, with a root and some nested
//! `.gitignore` files. With a manifest (one repository-relative path per line)
//! it mirrors that tree's shape twice — at the root and under `mirror2/` —
//! with tiny contents and the real `.gitignore` files copied from
//! `<checkout_root>`, and queues the first `<paths>` source files in listing
//! order. That is the shape that matters for the ignore check: its cost
//! follows directory listings, not file contents.
//!
//! # How to read it
//!
//! One process per run, so no warm state crosses arms. Compare builds by
//! running their binaries alternately and taking the minimum of several runs
//! of each; one run is a sample, not a result. The fixture's `.git` is a plain
//! directory, not a linked worktree's gitfile, so a live worktree's walks can
//! cost more than these.

use std::path::PathBuf;
use std::time::Instant;

use devmap_serve::Daemon;
use devmap_store::Store;

const PER_DIR: usize = 20;

fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().collect();
    let delete = args.get(1).is_some_and(|arg| arg == "--delete");
    if delete {
        args.remove(1);
    }
    let files: usize = args[1].parse()?;
    let work = PathBuf::from(&args[2]);
    let _ = std::fs::remove_dir_all(&work);
    let root = work.join("repo");
    std::fs::create_dir_all(root.join(".git"))?;
    std::fs::write(root.join(".gitignore"), "*.log\nbuild/\n!keep.log\n")?;
    let mut paths = Vec::new();
    if let (Some(manifest), Some(source)) = (args.get(3), args.get(4)) {
        let listed: Vec<String> = std::fs::read_to_string(manifest)?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        let indexable = |path: &str| {
            [
                ".rs", ".py", ".go", ".ts", ".tsx", ".js", ".java", ".kt", ".swift", ".c", ".h",
                ".cpp", ".rb", ".php", ".cs",
            ]
            .iter()
            .any(|ext| path.ends_with(ext))
        };
        for prefix in ["", "mirror2/"] {
            for rel in &listed {
                let file = root.join(format!("{prefix}{rel}"));
                if let Some(parent) = file.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if rel.ends_with(".gitignore") {
                    std::fs::copy(PathBuf::from(source).join(rel), &file)?;
                } else {
                    std::fs::write(&file, "x = 1\n")?;
                }
                if indexable(rel) && paths.len() < files {
                    paths.push(file);
                }
            }
        }
    }
    for index in 0..files.saturating_sub(paths.len()) {
        let dir = root.join(format!(
            "pkg{}/src/mod{}",
            index / (PER_DIR * 10),
            index / PER_DIR
        ));
        std::fs::create_dir_all(&dir)?;
        if index.is_multiple_of(PER_DIR) && (index / PER_DIR).is_multiple_of(5) {
            std::fs::write(dir.join(".gitignore"), "generated_*.py\n")?;
        }
        let file = dir.join(format!("f{index}.py"));
        std::fs::write(&file, format!("def f{index}():\n    return {index}\n"))?;
        paths.push(file);
    }
    let root = root.canonicalize()?;
    let store = Store::open(work.join("devmap.sqlite"))?;
    store.enqueue_pending_paths(&[root.display().to_string()])?;
    let daemon = Daemon::new(store, root.clone());
    while daemon.drain_pending_batch()? > 0 {}
    for (index, file) in paths.iter().enumerate() {
        if delete {
            std::fs::remove_file(file)?;
        } else {
            std::fs::write(file, format!("def f{index}():\n    return {}\n", index + 1))?;
        }
    }
    let queued: Vec<String> = paths
        .iter()
        .map(|file| {
            root.join(file.strip_prefix(work.join("repo")).unwrap_or(file))
                .display()
                .to_string()
        })
        .collect();
    let daemon_store_enqueue = Store::open(work.join("devmap.sqlite"))?;
    daemon_store_enqueue.enqueue_pending_paths(&queued)?;
    drop(daemon_store_enqueue);
    let started = Instant::now();
    let mut drained = 0;
    loop {
        let n = daemon.drain_pending_batch()?;
        if n == 0 {
            break;
        }
        drained += n;
    }
    let took = started.elapsed();
    println!(
        "files={files} drained={drained} ms={:.1}",
        took.as_secs_f64() * 1000.0
    );
    let _ = std::fs::remove_dir_all(&work);
    Ok(())
}
