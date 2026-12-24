// Temporary folders for tests, removed when the test ends, panics or is
// killed. `include!`d like its siblings, at a test file's top level or inside a
// test module in src/ (path relative to the including file):
//
//     include!("../../testsupport/scratch.rs");
//     let root = testdir::create("my-case");
//
// Layout: every test process owns one run folder in the system temporary
// folder, `devmap-test-<pid>-<id>/`, holding one `<tag>-<n>/` per call, and
// beside it `devmap-test-<pid>-<id>.lock`, which the process keeps locked.
//
// Three things remove folders:
//   1. a `TestDir` removes its own folder on drop, so also on a panic;
//   2. the last live `TestDir` of a process removes the run folder;
//   3. the first folder a process asks for sweeps the runs of dead processes,
//      because no drop runs in a process that was killed.
//
// The lock, not the pid, says whether an owner is alive: the kernel releases it
// when the process ends however it ends, and a reused pid does not hold it. The
// pid is in the name for people. Folders in the older per-test formats
// (`devmap-<tag>-<pid>-<nanos>`) carry no lock and are never swept.

#[allow(dead_code)] // each includer uses a subset
pub(crate) mod testdir {
    use std::cell::RefCell;
    use std::fs::{self, File, OpenOptions, TryLockError};
    use std::io::{self, ErrorKind, Write as _};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, Once, PoisonError, Weak};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const PREFIX: &str = "devmap-test-";
    const LOCK_SUFFIX: &str = ".lock";

    /// Set (to anything) to keep every folder for inspection. The next test
    /// process started without it sweeps them, so copy out what you need.
    pub(crate) const KEEP_ENV: &str = "DEVMAP_KEEP_TEST_DIRS";

    /// The most dead runs one process removes, and the time after which it
    /// starts no further removal. What is left waits for the next process.
    const SWEEP_MAX_RUNS: usize = 64;
    const SWEEP_TIME: Duration = Duration::from_secs(2);

    /// A new empty folder that lives until the calling thread ends. libtest
    /// gives each test a thread, so that is the end of the test, passed or
    /// panicked, after the test's own locals have dropped.
    ///
    /// Not for a fixture several tests share through a static: it would go with
    /// the first test that used it.
    pub(crate) fn create(tag: &str) -> PathBuf {
        thread_local! {
            static HELD: RefCell<Vec<TestDir>> = const { RefCell::new(Vec::new()) };
        }
        let dir = TestDir::new(tag);
        let path = dir.path.clone();
        HELD.with(|held| held.borrow_mut().push(dir));
        path
    }

    /// A path nothing exists at yet, inside a folder from [`create`].
    pub(crate) fn unused_path(tag: &str) -> PathBuf {
        create(tag).join("new")
    }

    /// A folder that is removed when this value drops.
    pub(crate) struct TestDir {
        path: PathBuf,
        // Dropped after this folder is gone; the last one ends the run.
        _run: Arc<Run>,
    }

    impl TestDir {
        pub(crate) fn new(tag: &str) -> TestDir {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let run = current_run();
            let number = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = run.path.join(format!("{tag}-{number}"));
            fs::create_dir(&path)
                .unwrap_or_else(|error| panic!("create test folder {}: {error}", path.display()));
            TestDir { path, _run: run }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            if keep() {
                report(&format!("kept test folder {}", self.path.display()));
            } else if let Err(error) = remove_tree(&self.path) {
                report(&format!(
                    "left test folder {}: {error}",
                    self.path.display()
                ));
            }
        }
    }

    /// This process's run folder and the lock that says it is in use.
    struct Run {
        path: PathBuf,
        lock_path: PathBuf,
        _lock: File,
    }

    impl Run {
        fn create(temp: &Path) -> io::Result<Run> {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            for _ in 0..100 {
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos() as u64);
                let id = nanos.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed)) as u32;
                let name = format!("{PREFIX}{}-{id:08x}", std::process::id());
                let lock_path = temp.join(format!("{name}{LOCK_SUFFIX}"));
                let lock = match OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(lock) => lock,
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(error),
                };
                // Until the lock is held, another process's sweep may take the
                // file for a dead run's and remove it. Then start over. Once it
                // is held and still there, no sweep can touch this run.
                match lock.try_lock() {
                    Ok(()) => {}
                    Err(TryLockError::WouldBlock) => continue,
                    Err(TryLockError::Error(error)) => return Err(error),
                }
                if !lock_path.exists() {
                    continue;
                }
                let path = temp.join(name);
                fs::create_dir(&path)?;
                return Ok(Run {
                    path,
                    lock_path,
                    _lock: lock,
                });
            }
            Err(io::Error::other("no free test run name in 100 attempts"))
        }
    }

    impl Drop for Run {
        fn drop(&mut self) {
            if keep() {
                return;
            }
            // The lock file goes last, and only after the folder: a folder
            // without one is a folder no sweep would ever find.
            match remove_tree(&self.path) {
                Ok(()) => {
                    let _ = fs::remove_file(&self.lock_path);
                }
                Err(error) => report(&format!("left test run {}: {error}", self.path.display())),
            }
        }
    }

    fn current_run() -> Arc<Run> {
        static CURRENT: Mutex<Weak<Run>> = Mutex::new(Weak::new());
        static SWEPT: Once = Once::new();
        let mut current = CURRENT.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(run) = current.upgrade() {
            return run;
        }
        let temp = std::env::temp_dir();
        SWEPT.call_once(|| {
            if !keep() {
                sweep(&temp);
            }
        });
        let run = Arc::new(Run::create(&temp).unwrap_or_else(|error| {
            panic!("create a test run folder in {}: {error}", temp.display())
        }));
        *current = Arc::downgrade(&run);
        run
    }

    /// Remove the run folders in `temp` whose process has ended, and return how
    /// many. Best effort and bounded; it never fails the test that triggers it.
    pub(crate) fn sweep(temp: &Path) -> usize {
        let deadline = Instant::now() + SWEEP_TIME;
        let mut removed = 0;
        let Ok(entries) = fs::read_dir(temp) else {
            return 0;
        };
        for entry in entries.filter_map(Result::ok) {
            if removed >= SWEEP_MAX_RUNS || Instant::now() >= deadline {
                break;
            }
            let name = entry.file_name();
            let Some(run) = name.to_str().and_then(run_of_lock) else {
                continue;
            };
            // `file_type` does not follow a symlink, so a planted one is not a file.
            if entry.file_type().is_ok_and(|kind| kind.is_file()) && sweep_run(temp, run, deadline)
            {
                removed += 1;
            }
        }
        removed
    }

    /// `devmap-test-<pid>-<8 hex digits>` of a lock file with exactly that name.
    fn run_of_lock(file_name: &str) -> Option<&str> {
        let run = file_name.strip_suffix(LOCK_SUFFIX)?;
        let (pid, id) = run.strip_prefix(PREFIX)?.split_once('-')?;
        let ours = !pid.is_empty()
            && pid.bytes().all(|b| b.is_ascii_digit())
            && id.len() == 8
            && id.bytes().all(|b| b.is_ascii_hexdigit());
        ours.then_some(run)
    }

    fn sweep_run(temp: &Path, run: &str, deadline: Instant) -> bool {
        let lock_path = temp.join(format!("{run}{LOCK_SUFFIX}"));
        let Ok(lock) = File::open(&lock_path) else {
            return false;
        };
        // Held: the owner is alive. Gone: another sweep finished first.
        if lock.try_lock().is_err() || !lock_path.exists() {
            return false;
        }
        let path = temp.join(run);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                // One test's folder at a time, so the deadline holds inside a
                // run too. A partly removed run keeps its lock file.
                for entry in fs::read_dir(&path).into_iter().flatten().flatten() {
                    if Instant::now() >= deadline {
                        return false;
                    }
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        let _ = remove_tree(&entry.path());
                    }
                }
                if remove_tree(&path).is_err() {
                    return false;
                }
            }
            Ok(_) => return false, // a symlink or file: not made here
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return false,
        }
        fs::remove_file(&lock_path).is_ok()
    }

    /// Remove a folder tree. Symlinks in it are removed, never followed. A
    /// folder a test left without write permission is opened up first, and a
    /// tree something is still writing to gets two more attempts.
    fn remove_tree(path: &Path) -> io::Result<()> {
        let mut attempt = 0;
        loop {
            match fs::remove_dir_all(path) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == ErrorKind::NotFound && !path.exists() => {
                    return Ok(())
                }
                Err(error) if attempt == 2 => return Err(error),
                Err(_) => {
                    attempt += 1;
                    open_up(path);
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    #[cfg(unix)]
    fn open_up(dir: &Path) {
        use std::os::unix::fs::PermissionsExt;
        // `set_permissions` follows symlinks, so only real folders get here.
        if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
            return;
        }
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                open_up(&entry.path());
            }
        }
    }

    #[cfg(not(unix))]
    fn open_up(_dir: &Path) {}

    fn keep() -> bool {
        std::env::var_os(KEEP_ENV).is_some()
    }

    /// Not `eprintln!`: this runs in drops, where its panic would abort.
    fn report(message: &str) {
        let _ = writeln!(io::stderr(), "{message}");
    }
}
