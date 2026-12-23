//! Which files a previous scan already read, and what their metadata was then.
//!
//! Deciding that nothing changed used to mean reading and hashing the whole
//! tree. [`ScanStatCache`] lets a scan reuse a file's recorded hash when the
//! file's identity on disk is exactly what it was: device, inode, size, mtime
//! and ctime. The walk itself, the policy and every refusal are untouched; the
//! only thing skipped is the read of a file that has not moved.
//!
//! **The racy case.** Timestamps have a granularity, so a file written twice
//! inside one tick can change content without changing its metadata. Git's rule
//! is used: an entry is recorded only when the file's timestamps were already
//! older than the start of the scan by more than [`RACY_WINDOW_NS`], the
//! coarsest granularity of a filesystem in use (FAT's two seconds). A file
//! touched more recently, or stamped in the future, is read again next time.
//!
//! **What it never decides.** A file that was refused is not recorded, so a
//! refusal is always re-derived. On a platform without a ctime and an inode the
//! cache answers nothing and every file is read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// How much older than the scan a file's timestamps must be to be trusted.
const RACY_WINDOW_NS: i128 = 2_000_000_000;

const MAGIC: &[u8; 8] = b"DMSCAN01";

/// Largest cache file read back. Far above any real tree (about 100 bytes a
/// file); a bigger one is not something this module wrote.
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// The metadata that must be identical for a recorded hash to stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStat {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
    ctime_ns: i64,
}

impl FileStat {
    /// The current metadata of the file `path` names, links followed as the
    /// read follows them. `None` when it cannot be read or cannot be trusted to
    /// identify content.
    #[cfg(unix)]
    pub(crate) fn of(path: &Path) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::metadata(path).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let nanos = |seconds: i64, part: i64| seconds.checked_mul(1_000_000_000)?.checked_add(part);
        Some(Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.size(),
            mtime_ns: nanos(metadata.mtime(), metadata.mtime_nsec())?,
            ctime_ns: nanos(metadata.ctime(), metadata.ctime_nsec())?,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn of(_path: &Path) -> Option<Self> {
        None
    }

    /// Whether both timestamps are old enough at `scan_started_ns` that a later
    /// write must show in them.
    fn settled(&self, scan_started_ns: i128) -> bool {
        i128::from(self.mtime_ns.max(self.ctime_ns)) + RACY_WINDOW_NS < scan_started_ns
    }
}

/// Recorded `(metadata, content hash)` per repo-relative path, for one root.
#[derive(Debug)]
pub struct ScanStatCache {
    path: PathBuf,
    root: String,
    entries: HashMap<String, (FileStat, u64)>,
    /// Entries this scan learned, folded in by [`Self::save`].
    learned: Vec<(String, FileStat, u64)>,
    scan_started_ns: i128,
    reused: usize,
}

impl ScanStatCache {
    /// The cache at `path` for the tree at `root`. A missing, foreign, torn or
    /// unreadable file is an empty cache: it costs one full read of the tree.
    pub fn load(path: &Path, root: &Path) -> Self {
        let mut cache = Self::empty(path, root);
        if let Some(entries) = read_entries(path, &cache.root) {
            cache.entries = entries;
        }
        cache
    }

    /// A cache that answers nothing and still records what the scan reads, for
    /// a build asked to read everything.
    pub fn empty(path: &Path, root: &Path) -> Self {
        let root = root
            .canonicalize()
            .unwrap_or_else(|_| root.to_path_buf())
            .to_string_lossy()
            .into_owned();
        Self {
            path: path.to_path_buf(),
            root,
            entries: HashMap::new(),
            learned: Vec::new(),
            scan_started_ns: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|elapsed| i128::try_from(elapsed.as_nanos()).ok())
                .unwrap_or(i128::MIN),
            reused: 0,
        }
    }

    /// Files the last scan answered from the cache instead of reading.
    pub fn reused(&self) -> usize {
        self.reused
    }

    /// The recorded hash of `relative`, if its metadata is still `stat`.
    pub(crate) fn hash_of(&self, relative: &str, stat: &FileStat) -> Option<u64> {
        let (recorded, hash) = self.entries.get(relative)?;
        (recorded == stat).then_some(*hash)
    }

    /// Fold in what one scan found. `read` holds the files that were read, with
    /// the metadata that was the same before and after the read.
    pub(crate) fn absorb(&mut self, reused: usize, read: Vec<(String, FileStat, u64)>) {
        self.reused = reused;
        let started = self.scan_started_ns;
        self.learned.extend(
            read.into_iter()
                .filter(|(_, stat, _)| stat.settled(started)),
        );
    }

    /// Write the cache back when the scan learned anything.
    ///
    /// Replaced whole through a rename, so a reader sees the old file or the
    /// new one. Not synced: a file torn by a crash fails its checksum and the
    /// next build reads the tree.
    pub fn save(&mut self) -> std::io::Result<()> {
        if self.learned.is_empty() {
            return Ok(());
        }
        for (path, stat, hash) in self.learned.drain(..) {
            self.entries.insert(path, (stat, hash));
        }
        // Paths that left the tree would otherwise stay for ever. Only looked
        // for here, on a build that is writing the file anyway.
        let root = PathBuf::from(&self.root);
        self.entries
            .retain(|path, _| std::fs::symlink_metadata(root.join(path)).is_ok());

        let mut ordered: Vec<_> = self.entries.iter().collect();
        ordered.sort_unstable_by(|left, right| left.0.cmp(right.0));
        let mut bytes = Vec::with_capacity(ordered.len() * 96 + 64);
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&hash_identity().to_le_bytes());
        put_str(&mut bytes, &self.root);
        bytes.extend_from_slice(&(ordered.len() as u64).to_le_bytes());
        for (path, (stat, hash)) in ordered {
            put_str(&mut bytes, path);
            for word in [
                stat.dev,
                stat.ino,
                stat.size,
                stat.mtime_ns as u64,
                stat.ctime_ns as u64,
                *hash,
            ] {
                bytes.extend_from_slice(&word.to_le_bytes());
            }
        }
        let checksum = crate::source_identity_bytes(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());

        let mut staged = self.path.clone().into_os_string();
        staged.push(format!(".{}.tmp", std::process::id()));
        let staged = PathBuf::from(staged);
        let written =
            std::fs::write(&staged, &bytes).and_then(|()| std::fs::rename(&staged, &self.path));
        if written.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
        written
    }
}

/// What the hash function answers for a fixed input. Recorded so that a cache
/// written under one definition of the content hash is not read under another.
fn hash_identity() -> u64 {
    crate::source_identity("devmap scan stat cache")
}

fn put_str(out: &mut Vec<u8>, text: &str) {
    out.extend_from_slice(&(text.len() as u32).to_le_bytes());
    out.extend_from_slice(text.as_bytes());
}

fn read_entries(path: &Path, root: &str) -> Option<HashMap<String, (FileStat, u64)>> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_CACHE_BYTES {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let body_len = bytes.len().checked_sub(8)?;
    let (body, checksum) = bytes.split_at(body_len);
    if crate::source_identity_bytes(body) != u64::from_le_bytes(checksum.try_into().ok()?) {
        return None;
    }
    let mut cursor = body;
    if take(&mut cursor, MAGIC.len())? != MAGIC
        || take_u64(&mut cursor)? != hash_identity()
        || take_str(&mut cursor)? != root
    {
        return None;
    }
    let count = usize::try_from(take_u64(&mut cursor)?).ok()?;
    let mut entries = HashMap::with_capacity(count.min(cursor.len() / 52));
    for _ in 0..count {
        let relative = take_str(&mut cursor)?.to_string();
        let mut word = || take_u64(&mut cursor);
        let stat = FileStat {
            dev: word()?,
            ino: word()?,
            size: word()?,
            mtime_ns: word()? as i64,
            ctime_ns: word()? as i64,
        };
        entries.insert(relative, (stat, word()?));
    }
    cursor.is_empty().then_some(entries)
}

fn take<'a>(cursor: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    if cursor.len() < len {
        return None;
    }
    let (head, tail) = cursor.split_at(len);
    *cursor = tail;
    Some(head)
}

fn take_u64(cursor: &mut &[u8]) -> Option<u64> {
    Some(u64::from_le_bytes(take(cursor, 8)?.try_into().ok()?))
}

fn take_str<'a>(cursor: &mut &'a [u8]) -> Option<&'a str> {
    let len = u32::from_le_bytes(take(cursor, 4)?.try_into().ok()?);
    std::str::from_utf8(take(cursor, len as usize)?).ok()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::scan_tree_hashes_and_manifests_with_stat_cache as scan;
    use std::fs;
    use std::time::Duration;

    fn repo(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!(
            "devmap-scan-stat-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("repo");
        fs::create_dir_all(&root).unwrap();
        (root, base.join("devmap.sqlite.scan-stats"))
    }

    /// Scan as if `later` had passed since the files were written, which is
    /// what lets an entry settle without sleeping through the racy window.
    fn scan_after(root: &Path, cache: &Path, later: Duration) -> (Vec<(String, u64)>, usize) {
        let mut stats = ScanStatCache::load(cache, root);
        stats.scan_started_ns += later.as_nanos() as i128;
        let scanned = scan(root, None, &mut stats).unwrap();
        stats.save().unwrap();
        (scanned.hashes.hashes, stats.reused())
    }

    const LATER: Duration = Duration::from_secs(10);

    #[test]
    fn an_unchanged_file_is_not_read_again_and_the_hashes_are_the_full_scans() {
        let (root, cache) = repo("reuse");
        fs::write(root.join("a.py"), "a = 1\n").unwrap();
        fs::write(root.join("b.py"), "b = 1\n").unwrap();
        let (first, reused) = scan_after(&root, &cache, LATER);
        assert_eq!(reused, 0);
        let (second, reused) = scan_after(&root, &cache, LATER);
        assert_eq!(reused, 2);
        assert_eq!(first, second);
        assert_eq!(second, crate::scan_tree_hashes(&root).unwrap().hashes);
    }

    #[test]
    fn a_file_written_inside_the_racy_window_is_read_again() {
        let (root, cache) = repo("racy");
        fs::write(root.join("a.py"), "a = 1\n").unwrap();
        for _ in 0..2 {
            let (_, reused) = scan_after(&root, &cache, Duration::ZERO);
            assert_eq!(reused, 0, "a fresh file's timestamps settle nothing");
        }
        assert!(
            !cache.exists(),
            "nothing was learned, so nothing is written"
        );
    }

    #[test]
    fn a_same_size_edit_under_a_restored_mtime_is_seen() {
        let (root, cache) = repo("mtime");
        let file = root.join("a.py");
        fs::write(&file, "a = 1\n").unwrap();
        let modified = fs::metadata(&file).unwrap().modified().unwrap();
        let (first, _) = scan_after(&root, &cache, LATER);
        std::thread::sleep(Duration::from_millis(20));
        fs::write(&file, "a = 2\n").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let (second, reused) = scan_after(&root, &cache, LATER);
        assert_eq!(reused, 0, "the ctime moved");
        assert_ne!(first, second);
    }

    #[test]
    fn a_file_replaced_by_another_of_the_same_size_is_seen() {
        let (root, cache) = repo("replace");
        fs::write(root.join("a.py"), "a = 1\n").unwrap();
        let (first, _) = scan_after(&root, &cache, LATER);
        fs::write(root.join("next"), "a = 2\n").unwrap();
        fs::rename(root.join("next"), root.join("a.py")).unwrap();
        let (second, reused) = scan_after(&root, &cache, LATER);
        assert_eq!(reused, 0);
        assert_ne!(first, second);
    }

    #[test]
    fn a_damaged_foreign_or_linked_cache_answers_nothing() {
        let (root, cache) = repo("damaged");
        fs::write(root.join("a.py"), "a = 1\n").unwrap();
        scan_after(&root, &cache, LATER);
        let good = fs::read(&cache).unwrap();
        assert_eq!(ScanStatCache::load(&cache, &root).entries.len(), 1);

        for at in [0, 9, good.len() / 2, good.len() - 1] {
            let mut bad = good.clone();
            bad[at] ^= 1;
            fs::write(&cache, &bad).unwrap();
            assert!(
                ScanStatCache::load(&cache, &root).entries.is_empty(),
                "byte {at}"
            );
        }
        for len in [0, 7, good.len() - 1] {
            fs::write(&cache, &good[..len]).unwrap();
            assert!(ScanStatCache::load(&cache, &root).entries.is_empty());
        }
        fs::write(&cache, &good).unwrap();
        let elsewhere = root.parent().unwrap();
        assert!(ScanStatCache::load(&cache, elsewhere).entries.is_empty());

        let moved = cache.with_extension("moved");
        fs::rename(&cache, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &cache).unwrap();
        assert!(ScanStatCache::load(&cache, &root).entries.is_empty());
    }

    #[test]
    fn a_refused_file_and_a_deleted_one_are_not_kept() {
        let (root, cache) = repo("refused");
        fs::write(root.join("bad.py"), [b'a', 0xff, b'\n']).unwrap();
        fs::write(root.join("gone.py"), "a = 1\n").unwrap();
        scan_after(&root, &cache, LATER);
        let loaded = ScanStatCache::load(&cache, &root);
        assert_eq!(
            loaded.entries.keys().collect::<Vec<_>>(),
            [&"gone.py".to_string()]
        );
        fs::remove_file(root.join("gone.py")).unwrap();
        fs::write(root.join("new.py"), "a = 1\n").unwrap();
        scan_after(&root, &cache, LATER);
        let loaded = ScanStatCache::load(&cache, &root);
        assert_eq!(
            loaded.entries.keys().collect::<Vec<_>>(),
            [&"new.py".to_string()]
        );
    }
}
