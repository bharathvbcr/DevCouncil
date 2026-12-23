//! Source hashes a long-lived process already took, and when they still hold.
//!
//! `status` answers whether the tree is the one that was indexed by hashing
//! every file in it. A daemon or an MCP server is asked that over and over
//! about a tree that has mostly not moved, and read all of it each time.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// How long a file must have been left alone, when its hash was taken, for the
/// hash to be remembered.
///
/// A second write inside one tick of the filesystem's clock leaves the same
/// timestamps as the first, so a hash taken in between would look current for
/// ever. Two seconds is the coarsest tick in use (FAT); git answers the same
/// race by reading such a file again.
///
/// One write stays out of reach of any such rule: a store through a shared
/// writable mapping to a page that is already dirty moves no timestamp until
/// the kernel writes the page back. git trusts the same fields, and has the
/// same gap; a source file edited through a mapping held open is not one of
/// the ways an editor, a formatter or git itself writes.
const SETTLED: Duration = Duration::from_secs(2);

/// Trees remembered at once. The least recently scanned is dropped first.
const MAX_ROOTS: usize = 4;

/// What says a path still leads to the bytes that were hashed.
///
/// `ctime` is the field that matters: `utime`, `cp -p`, `rsync --times` and an
/// archive can put an old `mtime` back on new content, and nothing can put an
/// old `ctime` back. Device and inode catch a file, or a link's target, that
/// was replaced by another.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Identity {
    #[cfg(unix)]
    fn of(metadata: &fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        Some(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    /// Without a change time there is nothing to trust, so nothing is
    /// remembered and every scan reads every file.
    #[cfg(not(unix))]
    fn of(_metadata: &fs::Metadata) -> Option<Self> {
        None
    }

    /// Both timestamps are at least [`SETTLED`] before `now`. A timestamp ahead
    /// of the clock is not settled.
    fn settled_before(&self, now: SystemTime) -> bool {
        let Some(horizon) = now
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|since| since.checked_sub(SETTLED))
        else {
            return false;
        };
        let horizon = (
            i64::try_from(horizon.as_secs()).unwrap_or(i64::MAX),
            i64::from(horizon.subsec_nanos()),
        );
        self.modified < horizon && self.changed < horizon
    }
}

type Remembered = HashMap<String, (Identity, u64)>;

/// Hashes of the files of a few source trees, each kept with the identity of
/// the file it was taken from. In memory only, for the life of the process.
#[derive(Debug, Default)]
pub struct SourceHashMemo {
    /// Most recently scanned last.
    roots: Mutex<Vec<(PathBuf, Arc<Remembered>)>>,
}

impl SourceHashMemo {
    pub const fn new() -> Self {
        Self {
            roots: Mutex::new(Vec::new()),
        }
    }

    /// What is remembered of `root` now, and a place for what one scan of it
    /// finds. Two scans at once each start from the same memory, and the one
    /// that finishes last is the one kept.
    pub(crate) fn for_root(&self, root: &Path) -> RootMemo<'_> {
        let known = self
            .roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(held, _)| held == root)
            .map(|(_, known)| Arc::clone(known))
            .unwrap_or_default();
        RootMemo {
            memo: self,
            root: root.to_path_buf(),
            known,
            found: Mutex::new(HashMap::new()),
        }
    }
}

/// One scan's use of a [`SourceHashMemo`].
pub(crate) struct RootMemo<'a> {
    memo: &'a SourceHashMemo,
    root: PathBuf,
    known: Arc<Remembered>,
    found: Mutex<Remembered>,
}

impl RootMemo<'_> {
    /// [`crate::hash_source_streaming`], without the read when `path` still has
    /// the identity it had when its hash was remembered.
    pub(crate) fn hash(&self, relative: &str, path: &Path) -> std::io::Result<(u64, u64)> {
        if let Some(entry @ (identity, hash)) = self.known.get(relative) {
            if fs::metadata(path)
                .ok()
                .filter(fs::Metadata::is_file)
                .and_then(|metadata| Identity::of(&metadata))
                == Some(*identity)
            {
                self.remember(relative, *entry);
                return Ok((*hash, identity.bytes));
            }
        }
        // Before the first byte is read: a write after this moment has a later
        // timestamp than one settled at it.
        let started = SystemTime::now();
        let (hash, bytes, metadata) = crate::hash_source_and_stat(path, crate::MAX_SOURCE_BYTES)?;
        if let Some(identity) = Identity::of(&metadata).filter(|id| id.settled_before(started)) {
            self.remember(relative, (identity, hash));
        }
        Ok((hash, bytes))
    }

    fn remember(&self, relative: &str, entry: (Identity, u64)) {
        self.found
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(relative.to_string(), entry);
    }

    /// Make what this scan saw the memory of its root. A file it did not see is
    /// forgotten, so the memory never outgrows the tree.
    pub(crate) fn keep(self) {
        let found = self
            .found
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let mut roots = self
            .memo
            .roots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        roots.retain(|(held, _)| *held != self.root);
        if roots.len() == MAX_ROOTS {
            roots.remove(0);
        }
        roots.push((self.root, Arc::new(found)));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "devmap-source-memo-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn remembered(memo: &SourceHashMemo, root: &Path) -> Vec<String> {
        let mut names: Vec<String> = memo.for_root(root).known.keys().cloned().collect();
        names.sort();
        names
    }

    fn scan(memo: &SourceHashMemo, root: &Path) -> Vec<(String, u64)> {
        crate::scan_tree_hashes_and_manifests_remembered(root, None, None, memo)
            .unwrap()
            .hashes
            .hashes
    }

    fn plain(root: &Path) -> Vec<(String, u64)> {
        crate::scan_tree_hashes_and_manifests(root)
            .unwrap()
            .hashes
            .hashes
    }

    #[test]
    fn a_file_written_just_now_is_read_again_and_a_settled_one_is_not() {
        let root = scratch("settle");
        fs::write(root.join("a.py"), "x = 1\n").unwrap();
        let memo = SourceHashMemo::new();
        assert_eq!(scan(&memo, &root), plain(&root));
        assert!(
            remembered(&memo, &root).is_empty(),
            "a file changed within the last tick must not be remembered"
        );
        std::thread::sleep(SETTLED + Duration::from_millis(200));
        assert_eq!(scan(&memo, &root), plain(&root));
        assert_eq!(remembered(&memo, &root), ["a.py"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn every_kind_of_change_to_a_remembered_file_is_seen() {
        let root = scratch("changes");
        for name in ["same_size.py", "replaced.py", "gone.py", "kept.py"] {
            fs::write(root.join(name), "x = 1\n").unwrap();
        }
        std::thread::sleep(SETTLED + Duration::from_millis(200));
        let memo = SourceHashMemo::new();
        scan(&memo, &root);
        assert_eq!(remembered(&memo, &root).len(), 4);

        // Same length, and the old mtime put back: only ctime tells.
        let path = root.join("same_size.py");
        let before = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, "x = 2\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before)
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), before);
        // Another file moved over it.
        fs::write(root.join("incoming"), "x = 3\n").unwrap();
        fs::rename(root.join("incoming"), root.join("replaced.py")).unwrap();
        fs::remove_file(root.join("gone.py")).unwrap();
        fs::write(root.join("new.py"), "y = 1\n").unwrap();

        let again = scan(&memo, &root);
        assert_eq!(again, plain(&root));
        assert_eq!(remembered(&memo, &root), ["kept.py"]);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_remembered_file_still_counts_against_the_byte_budget() {
        let root = scratch("budget");
        fs::write(root.join("a.py"), "x = 1\n".repeat(100)).unwrap();
        std::thread::sleep(SETTLED + Duration::from_millis(200));
        let memo = SourceHashMemo::new();
        scan(&memo, &root);
        assert_eq!(remembered(&memo, &root), ["a.py"]);
        let bounded =
            crate::scan_tree_hashes_and_manifests_remembered(&root, None, Some(10), &memo);
        assert!(bounded.is_err_and(|error| error.is::<crate::ScanBudgetExceeded>()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn only_the_most_recent_trees_are_remembered() {
        let memo = SourceHashMemo::new();
        let roots: Vec<PathBuf> = (0..=MAX_ROOTS)
            .map(|n| PathBuf::from(format!("/r{n}")))
            .collect();
        for root in &roots {
            memo.for_root(root).keep();
        }
        let held = memo.roots.lock().unwrap();
        assert_eq!(held.len(), MAX_ROOTS);
        assert!(held.iter().all(|(root, _)| *root != roots[0]));
    }
}
