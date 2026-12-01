//! The log directory: where it is, how a file in it is opened, when the live
//! file rotates, and what is pruned.
//!
//! Everything here takes the instant it judges by, so the tests drive day and
//! age rules without waiting. The directory is shared with other writers (the
//! Go `devcouncil` binary writes `devcouncil.log` beside these), which is why
//! every rule is keyed on our exact stems and nothing else.

use std::ffi::OsString;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::clock;

/// The two file stems this binary owns: the long-running modes and the hook.
pub(crate) const STEM_SERVING: &str = "devmap";
pub(crate) const STEM_HOOK: &str = "devmap-hook";
pub(crate) const STEMS: [&str; 2] = [STEM_SERVING, STEM_HOOK];

/// Rotation and retention. One value, so `devmap logs` reports what the
/// writer enforces rather than a second copy of the numbers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Policy {
    /// The live file rotates once it is larger than this.
    pub(crate) rotate_bytes: u64,
    /// An archive older than this (by mtime) is removed.
    pub(crate) retain: Duration,
    /// All our files together may not exceed this; oldest archives go first.
    pub(crate) dir_cap_bytes: u64,
    /// Entries one prune will examine. A directory with more is not walked
    /// to its end, so a pointed-at huge directory cannot stall the writer.
    pub(crate) max_entries: usize,
}

impl Policy {
    pub(crate) const DEFAULT: Policy = Policy {
        rotate_bytes: 2 * 1024 * 1024,
        retain: Duration::from_secs(7 * 24 * 3600),
        dir_cap_bytes: 64 * 1024 * 1024,
        max_entries: 4096,
    };
    pub(crate) const RETAIN_DAYS: u64 = 7;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Platform {
    Mac,
    Windows,
    Other,
}

impl Platform {
    pub(crate) fn current() -> Platform {
        if cfg!(target_os = "macos") {
            Platform::Mac
        } else if cfg!(windows) {
            Platform::Windows
        } else {
            Platform::Other
        }
    }
}

/// Whether `DEVMAP_FILE_LOG` leaves the file log on. Only an explicit falsy
/// value turns it off; an unset or unrecognised value keeps the default.
pub(crate) fn enabled(env: &dyn Fn(&str) -> Option<OsString>) -> bool {
    match env("DEVMAP_FILE_LOG").and_then(|value| value.into_string().ok()) {
        Some(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
        None => true,
    }
}

/// The per-user log directory. `DEVMAP_LOG_DIR` wins and must be absolute: a
/// relative one would resolve against the working directory, which for a hook
/// is the repository, and the log is never written inside a repository.
pub(crate) fn resolve_dir(
    env: &dyn Fn(&str) -> Option<OsString>,
    platform: Platform,
) -> Result<PathBuf, String> {
    let nonempty = |key: &str| env(key).filter(|value| !value.is_empty());
    if let Some(explicit) = nonempty("DEVMAP_LOG_DIR") {
        let path = PathBuf::from(explicit);
        return if path.is_absolute() {
            Ok(path)
        } else {
            Err(format!(
                "DEVMAP_LOG_DIR={} is not an absolute path",
                path.display()
            ))
        };
    }
    let home = || {
        nonempty("HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or_else(|| "no absolute HOME to place the log directory under".to_string())
    };
    match platform {
        Platform::Mac => Ok(home()?.join("Library").join("Logs").join("DevCouncil")),
        Platform::Windows => nonempty("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .map(|base| base.join("DevCouncil").join("logs"))
            .ok_or_else(|| "no absolute LOCALAPPDATA to place the log directory under".into()),
        Platform::Other => {
            let state = nonempty("XDG_STATE_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute());
            let base = match state {
                Some(state) => state,
                None => home()?.join(".local").join("state"),
            };
            Ok(base.join("devcouncil").join("logs"))
        }
    }
}

pub(crate) fn live_path(dir: &Path, stem: &str) -> PathBuf {
    dir.join(format!("{stem}.log"))
}

/// Create the directory (0700 on Unix) when it is not there. A directory that
/// already exists is left as it is: it may be one the user chose.
pub(crate) fn ensure_dir(dir: &Path) -> io::Result<()> {
    if dir.is_dir() {
        return Ok(());
    }
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Open `path` for appending, refusing anything that is not a plain file we
/// are the only name for.
///
/// `O_NOFOLLOW` makes a planted symlink at the live name an error rather than
/// a write through it; `O_NONBLOCK` keeps a FIFO planted there from hanging
/// the open (it is refused by the type check that follows). A file with a
/// second hard link is refused because appending to it would also write
/// wherever the other name lives.
pub(crate) fn open_append(path: &Path) -> io::Result<File> {
    open_plain(path, false)
}

/// [`open_append`] for the rotation lock sidecar, with read access as well.
///
/// `File::try_lock` is `LockFileEx` on Windows, which needs a handle with
/// read or write *data* access. An append-only handle has neither (std asks
/// for `FILE_GENERIC_WRITE & !FILE_WRITE_DATA`), so every lock attempt failed
/// with `ERROR_ACCESS_DENIED` and no live file on Windows ever rotated. On
/// Unix `flock` takes any descriptor; the extra read access changes nothing.
fn open_lock(path: &Path) -> io::Result<File> {
    open_plain(path, true)
}

fn open_plain(path: &Path, read: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(read).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if let Ok(existing) = fs::symlink_metadata(path) {
        if existing.file_type().is_symlink() {
            return Err(refused(path, "is a symbolic link"));
        }
    }
    let file = options.open(path)?;
    check_plain(&file.metadata()?, path)?;
    Ok(file)
}

fn check_plain(metadata: &Metadata, path: &Path) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(refused(path, "is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(refused(path, "has more than one hard link"));
        }
    }
    Ok(())
}

fn refused(path: &Path, why: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("{} {why}; refusing to log to it", path.display()),
    )
}

/// Whether the file at `path` is no longer the one `file` has open (renamed
/// away by another process's rotation, or deleted), so appends to `file`
/// would land in an archive.
pub(crate) fn is_stale(file: &File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let (Ok(open), Ok(named)) = (file.metadata(), fs::symlink_metadata(path)) else {
            return true;
        };
        open.dev() != named.dev() || open.ino() != named.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        fs::symlink_metadata(path).is_err()
    }
}

fn mtime(metadata: &Metadata) -> SystemTime {
    metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)
}

/// Whether the live file should be rotated now: too large, or last written on
/// a UTC day other than today's.
pub(crate) fn rotation_due(metadata: &Metadata, now: SystemTime, policy: &Policy) -> bool {
    metadata.len() > policy.rotate_bytes || clock::utc_day(mtime(metadata)) != clock::utc_day(now)
}

/// Whether the live file at `live` exists as a plain file and is due.
pub(crate) fn rotation_due_for(live: &Path, now: SystemTime, policy: &Policy) -> bool {
    match fs::symlink_metadata(live) {
        Ok(metadata) => metadata.is_file() && rotation_due(&metadata, now, policy),
        Err(_) => false,
    }
}

/// `devmap.<stamp>.log`, or `devmap.<stamp>.1.log` when that name is taken.
fn free_archive_name(dir: &Path, stem: &str, stamp: &str) -> io::Result<PathBuf> {
    let first = dir.join(format!("{stem}.{stamp}.log"));
    if fs::symlink_metadata(&first).is_err() {
        return Ok(first);
    }
    for suffix in 1..=10_000u32 {
        let candidate = dir.join(format!("{stem}.{stamp}.{suffix}.log"));
        if fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err(io::Error::other("no free archive name"))
}

/// Take the `<stem>.log.lock` advisory lock, waiting a bounded time. `None`
/// when another process keeps it: the caller skips rotating and appends on.
fn acquire_rotation_lock(dir: &Path, stem: &str) -> io::Result<Option<File>> {
    let lock = open_lock(&dir.join(format!("{stem}.log.lock")))?;
    for attempt in 0..20 {
        match lock.try_lock() {
            Ok(()) => return Ok(Some(lock)),
            Err(fs::TryLockError::WouldBlock) => {
                if attempt < 19 {
                    std::thread::sleep(Duration::from_millis(25));
                }
            }
            Err(fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(None)
}

/// Rotate `<stem>.log` when it is due. Safe across processes: the decision is
/// made again under the sidecar lock, so two processes that both saw it due
/// produce one archive. The archive is named for the file's last write, which
/// rename preserves, so its name and its mtime agree.
///
/// Returns the archive path when this call rotated.
pub(crate) fn rotate_if_due(
    dir: &Path,
    stem: &str,
    now: SystemTime,
    policy: &Policy,
) -> io::Result<Option<PathBuf>> {
    let live = live_path(dir, stem);
    let due = |path: &Path| match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {
            Some((rotation_due(&metadata, now, policy), metadata))
        }
        _ => None,
    };
    match due(&live) {
        Some((true, _)) => {}
        _ => return Ok(None),
    }
    let Some(lock) = acquire_rotation_lock(dir, stem)? else {
        return Ok(None);
    };
    let outcome = match due(&live) {
        Some((true, metadata)) => {
            let target = free_archive_name(dir, stem, &clock::archive_stamp(mtime(&metadata)))?;
            fs::rename(&live, &target).map(|()| Some(target))
        }
        _ => Ok(None),
    };
    let _ = lock.unlock();
    outcome
}

/// Which stem an archive name belongs to, if it is one of ours.
/// `devmap.2026-11-28T100000Z.log` and `devmap-hook.…1.log` match; the live
/// files, the lock sidecars and every foreign name do not.
pub(crate) fn archive_stem(name: &str) -> Option<&'static str> {
    for stem in STEMS {
        let Some(rest) = name
            .strip_prefix(stem)
            .and_then(|rest| rest.strip_prefix('.'))
            .and_then(|rest| rest.strip_suffix(".log"))
        else {
            continue;
        };
        let (stamp, counter) = match rest.split_once('.') {
            Some((stamp, counter)) => (stamp, Some(counter)),
            None => (rest, None),
        };
        let counter_ok = counter.is_none_or(|counter| {
            !counter.is_empty() && counter.bytes().all(|byte| byte.is_ascii_digit())
        });
        if clock::is_archive_stamp(stamp) && counter_ok {
            return Some(stem);
        }
    }
    None
}

fn live_stem(name: &str) -> Option<&'static str> {
    STEMS
        .into_iter()
        .find(|stem| name.strip_suffix(".log") == Some(stem))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Live,
    Archive,
}

#[derive(Clone, Debug)]
pub(crate) struct LogFile {
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    pub(crate) stem: &'static str,
    pub(crate) kind: Kind,
    pub(crate) size: u64,
    pub(crate) modified: SystemTime,
}

/// Our files in `dir` (regular files only; a symlink named like ours is not
/// listed and never pruned), newest first. The `bool` is whether the walk
/// stopped at `max_entries`.
pub(crate) fn list(dir: &Path, max_entries: usize) -> io::Result<(Vec<LogFile>, bool)> {
    let mut files = Vec::new();
    let mut capped = false;
    for (seen, entry) in fs::read_dir(dir)?.enumerate() {
        if seen >= max_entries {
            capped = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let (stem, kind) = match (live_stem(&name), archive_stem(&name)) {
            (Some(stem), _) => (stem, Kind::Live),
            (None, Some(stem)) => (stem, Kind::Archive),
            (None, None) => continue,
        };
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        files.push(LogFile {
            path: entry.path(),
            name,
            stem,
            kind,
            size: metadata.len(),
            modified: mtime(&metadata),
        });
    }
    files.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| b.name.cmp(&a.name))
    });
    Ok((files, capped))
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Pruned {
    pub(crate) removed: usize,
    pub(crate) bytes: u64,
}

/// Remove archives older than the retention window, then the oldest archives
/// until our files fit the directory cap. Live files are never removed.
pub(crate) fn prune(dir: &Path, now: SystemTime, policy: &Policy) -> io::Result<Pruned> {
    let (files, _) = list(dir, policy.max_entries)?;
    let mut report = Pruned::default();
    let mut remove = |file: &LogFile| match fs::remove_file(&file.path) {
        Ok(()) => {
            report.removed += 1;
            report.bytes += file.size;
            true
        }
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    let mut kept: Vec<&LogFile> = Vec::new();
    for file in &files {
        let expired = file.kind == Kind::Archive && clock::age(now, file.modified) > policy.retain;
        if !(expired && remove(file)) {
            kept.push(file);
        }
    }
    let mut total: u64 = kept.iter().map(|file| file.size).sum();
    // `kept` is newest first, so the oldest archive is the last one.
    for file in kept.iter().rev() {
        if total <= policy.dir_cap_bytes {
            break;
        }
        if file.kind == Kind::Archive && remove(file) {
            total = total.saturating_sub(file.size);
        }
    }
    Ok(report)
}

/// Bytes read from the end of a file for `--tail`. A line cut by this bound
/// is dropped rather than shown torn.
const TAIL_WINDOW: u64 = 4 * 1024 * 1024;

fn read_tail_window(path: &Path) -> io::Result<Vec<String>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(refused(path, "is not a regular file"));
    }
    let len = metadata.len();
    let start = len.saturating_sub(TAIL_WINDOW);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(TAIL_WINDOW).read_to_end(&mut bytes)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    }
    Ok(lines.map(str::to_owned).collect())
}

/// The last `count` lines of the newest archive and the live file of `stem`,
/// oldest first. The archive is read only when the live file has too few.
pub(crate) fn tail(dir: &Path, stem: &str, count: usize) -> io::Result<Vec<String>> {
    let (files, _) = list(dir, Policy::DEFAULT.max_entries)?;
    let mut lines = match files
        .iter()
        .find(|f| f.stem == stem && f.kind == Kind::Live)
    {
        Some(live) => read_tail_window(&live.path)?,
        None => Vec::new(),
    };
    if lines.len() < count {
        if let Some(archive) = files
            .iter()
            .find(|f| f.stem == stem && f.kind == Kind::Archive)
        {
            let mut older = read_tail_window(&archive.path)?;
            older.append(&mut lines);
            lines = older;
        }
    }
    let skip = lines.len().saturating_sub(count);
    Ok(lines.split_off(skip))
}

#[cfg(test)]
mod lock_tests {
    use std::io::Read;

    use super::*;

    /// The handle the rotation lock is taken on can read: `LockFileEx` (what
    /// `try_lock` is on Windows) refuses one that cannot read or write data,
    /// and append-only is neither. Read access is the part a Unix run can see.
    #[test]
    fn the_rotation_lock_is_taken_on_a_handle_that_can_read() {
        let dir =
            std::env::temp_dir().join(format!("devmap-filelog-lockhandle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let lock = acquire_rotation_lock(&dir, STEM_SERVING)
            .unwrap()
            .expect("an uncontended lock is taken");
        let mut byte = [0u8; 1];
        let read = (&lock).read(&mut byte);
        assert!(read.is_ok(), "the lock handle cannot read: {read:?}");
        drop(lock);
        let _ = fs::remove_dir_all(&dir);
    }
}
