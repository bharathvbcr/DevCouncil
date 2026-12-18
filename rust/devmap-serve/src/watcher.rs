use notify::event::{CreateKind, ModifyKind, RemoveKind};
use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Sender};
#[cfg(target_os = "macos")]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tracing::{debug, info, warn};

use devmap_extract::{
    git_metadata, global_excludes_path, ignore_rule_files, ignore_verdict_with, is_cache_directory,
    is_ignore_rule_file, paths::STATE_DIR_NAMES, repo_relative_key, walk_builder_with_entry_filter,
    IgnoreVerdict, PathPolicy, SiblingChurn,
};

const MAX_IGNORE_CACHE_ENTRIES: usize = 8_192;

/// How many releases of the debounce buffer ask a held path's ignore verdict
/// again. Each recheck is one debounce window after the last; the last one
/// tolerates sibling churn, and a path still unsettled then is let go.
const MAX_UNSETTLED_RECHECKS: u32 = 3;

/// How long one release of the debounce buffer may spend asking held paths
/// again. Each answer is a few stats and walks, so the budget is checked
/// between paths; it cannot cut short one blocked syscall (a hung network
/// mount), which the per-event verdicts on the watch loop are exposed to in the
/// same way. An ordinary release carries the paths it did not reach to the next
/// one; stopping, which has no next one, drops them.
const RECHECK_BUDGET: Duration = Duration::from_secs(2);

/// What is at a rule or boundary file's path, as far as the rules care.
///
/// A boundary marker (`.git`, `.jj`) is usually a directory, and one
/// appearing or going away moves what the rules say as surely as an edit to a
/// `.gitignore` does; a stamp that read every non-file as "nothing there" could
/// not see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RuleEntryKind {
    Missing,
    File,
    Directory,
    Other,
}

/// One rule or boundary file as it stood when a verdict was read under it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IgnoreRuleStamp {
    path: PathBuf,
    kind: RuleEntryKind,
    len: Option<u64>,
    modified: Option<SystemTime>,
    /// The inode, on unix: a save by rename can keep the length and land
    /// inside one modification-time tick, and only the new inode shows it.
    ino: Option<u64>,
}

impl IgnoreRuleStamp {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn missing(path: PathBuf) -> Self {
        Self {
            path,
            kind: RuleEntryKind::Missing,
            len: None,
            modified: None,
            ino: None,
        }
    }
}

#[cfg(unix)]
fn inode(metadata: &std::fs::Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    Some(metadata.ino())
}

#[cfg(not(unix))]
fn inode(_: &std::fs::Metadata) -> Option<u64> {
    None
}

/// Stamp one rule or boundary file. A file is stamped by length and
/// modification time; anything else by what it is.
pub(crate) fn stamp_ignore_rule(rule: PathBuf) -> anyhow::Result<IgnoreRuleStamp> {
    match std::fs::metadata(&rule) {
        Ok(metadata) if metadata.is_file() => Ok(IgnoreRuleStamp {
            path: rule,
            kind: RuleEntryKind::File,
            len: Some(metadata.len()),
            modified: metadata.modified().ok(),
            ino: inode(&metadata),
        }),
        Ok(metadata) => Ok(IgnoreRuleStamp {
            path: rule,
            kind: if metadata.is_dir() {
                RuleEntryKind::Directory
            } else {
                RuleEntryKind::Other
            },
            len: None,
            modified: None,
            ino: inode(&metadata),
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(IgnoreRuleStamp::missing(rule))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug)]
struct CachedIgnoreVerdict {
    rule_stamps: Vec<IgnoreRuleStamp>,
    ignored: bool,
}

#[derive(Debug)]
struct CachedPathPolicy {
    root: PathBuf,
    git_entry_stamp: IgnoreRuleStamp,
    git_index_stamp: Option<IgnoreRuleStamp>,
    env_stamp: String,
    policy: PathPolicy,
}

/// Where [`IgnoreVerdictCache`] gets a verdict it does not hold.
type VerdictSource = fn(&Path, &Path, bool, SiblingChurn) -> anyhow::Result<IgnoreVerdict>;

#[derive(Debug)]
struct IgnoreVerdictCache {
    /// The extract kernel's verdict; a test substitutes one it can schedule.
    verdict: VerdictSource,
    /// Only [`IgnoreVerdict::Settled`] answers read with
    /// [`SiblingChurn::Disturbs`]. An absent-path answer describes one
    /// instant, and keeping it handed "not ignored" to an ignored file deleted
    /// and then recreated under the same name.
    entries: BTreeMap<(PathBuf, bool), CachedIgnoreVerdict>,
    rebuilds: usize,
    /// Rule-file diagnostics already logged, so a `.gitignore` line the kernel
    /// cannot compile is reported once rather than once per event for the life
    /// of the daemon. Bounded by the number of distinct rule files, and cleared
    /// with the verdicts whenever a rule file changes — so an edit that fixes
    /// the line stops the message, and one that breaks a new line prints it.
    reported_rule_problems: BTreeSet<String>,
    /// Whether an unreadable/broken root `.git` metadata pointer has already
    /// been warned about on this watcher loop.
    warned_broken_git_metadata: bool,
    /// Cached `PathPolicy::for_root(root)` invalidated when `.git/index` or
    /// `DEVMAP_INDEX_EXCLUDES` changes.
    policy_cache: Option<CachedPathPolicy>,
}

impl Default for IgnoreVerdictCache {
    fn default() -> Self {
        Self {
            verdict: ignore_verdict_with,
            entries: BTreeMap::new(),
            rebuilds: 0,
            reported_rule_problems: BTreeSet::new(),
            warned_broken_git_metadata: false,
            policy_cache: None,
        }
    }
}

impl IgnoreVerdictCache {
    fn rule_stamps(root: &Path, path: &Path, is_dir: bool) -> anyhow::Result<Vec<IgnoreRuleStamp>> {
        ignore_rule_files(root, path, is_dir)?
            .into_iter()
            .map(stamp_ignore_rule)
            .collect()
    }

    /// Whether `path` is ignored, or `None` while its entry moves too much to
    /// tell ([`IgnoreVerdict::Unsettled`]). Only a settled verdict is kept.
    #[cfg(test)]
    fn check(&mut self, root: &Path, path: &Path, is_dir: bool) -> anyhow::Result<Option<bool>> {
        self.check_with(root, path, is_dir, SiblingChurn::Disturbs)
    }

    /// [`Self::check`], reading sibling churn per `churn`. An answer read with
    /// [`SiblingChurn::Tolerated`] is a last answer, used and never kept.
    fn check_with(
        &mut self,
        root: &Path,
        path: &Path,
        is_dir: bool,
        churn: SiblingChurn,
    ) -> anyhow::Result<Option<bool>> {
        let key = (path.to_path_buf(), is_dir);
        let rule_stamps = Self::rule_stamps(root, path, is_dir)?;
        if let Some(cached) = self.entries.get(&key) {
            if cached.rule_stamps == rule_stamps {
                return Ok(Some(cached.ignored));
            }
        }

        let verdict = (self.verdict)(root, path, is_dir, churn)?;
        for problem in verdict.problems() {
            if self.reported_rule_problems.insert(problem.clone()) {
                warn!("{problem}");
            }
        }
        self.rebuilds = self.rebuilds.saturating_add(1);
        let (IgnoreVerdict::Settled { ignored, .. }, SiblingChurn::Disturbs) = (&verdict, churn)
        else {
            // Neither an absent-path answer nor no answer is a fact about the
            // path, and a churn-tolerant one is blind to a rename away and
            // back, so none is kept, and none may leave a stale one standing.
            self.entries.remove(&key);
            return Ok(verdict.ignored());
        };
        let ignored = *ignored;
        if self.entries.len() >= MAX_IGNORE_CACHE_ENTRIES && !self.entries.contains_key(&key) {
            self.entries.clear();
        }
        self.entries.insert(
            key,
            CachedIgnoreVerdict {
                rule_stamps,
                ignored,
            },
        );
        Ok(Some(ignored))
    }

    /// Clear every verdict when a rule file the walk reads changes.
    ///
    /// Which files those are is `devmap_extract::is_ignore_rule_file`'s
    /// answer, beside the walk configuration it describes. Spelled here as
    /// "`.gitignore` or `info/exclude`", an edit to `.ignore` never
    /// re-evaluated anything. The global excludes file lives outside the
    /// watched tree, so no event names it; the per-lookup rule stamps catch
    /// an edit to it instead.
    fn observe_rule_event(&mut self, path: &Path) -> bool {
        let is_rule = is_ignore_rule_file(path);
        if is_rule {
            self.entries.clear();
            // The diagnostics describe the file that just changed, so they are
            // stale for the same reason the verdicts are.
            self.reported_rule_problems.clear();
        }
        is_rule
    }

    fn path_policy(&mut self, root: &Path) -> &PathPolicy {
        let git_entry_stamp = stamp_ignore_rule(root.join(".git"))
            .unwrap_or_else(|_| IgnoreRuleStamp::missing(root.join(".git")));
        let git_index_stamp = git_metadata(root)
            .ok()
            .flatten()
            .and_then(|meta| stamp_ignore_rule(meta.git_dir.join("index")).ok());
        let env_stamp = PathPolicy::from_env().rule_set_stamp();
        let needs_rebuild = !matches!(
            &self.policy_cache,
            Some(cached)
                if cached.root == root
                    && cached.git_entry_stamp == git_entry_stamp
                    && cached.git_index_stamp == git_index_stamp
                    && cached.env_stamp == env_stamp
        );
        if needs_rebuild {
            self.policy_cache = Some(CachedPathPolicy {
                root: root.to_path_buf(),
                git_entry_stamp,
                git_index_stamp,
                env_stamp,
                policy: PathPolicy::for_root(root),
            });
        }
        &self
            .policy_cache
            .as_ref()
            .expect("policy_cache populated above")
            .policy
    }

    #[cfg(test)]
    fn rebuild_count(&self) -> usize {
        self.rebuilds
    }
}

/// Upper bound on how long a batch may sit unflushed while events keep
/// arriving. The debounce flushes only after `DEBOUNCE` of silence, so a
/// continuously churning tree (a build system, an editor autosave loop) never
/// went quiet and the buffered paths were never delivered — the daemon fell
/// behind forever. The cap forces delivery once the oldest pending path has
/// waited this long, even mid-storm.
const MAX_DEBOUNCE_HOLD: Duration = Duration::from_secs(10);

/// The most paths the debounce buffer will itemise before collapsing to a
/// whole-tree rescan.
///
/// K-B2. `pending` was an uncapped `BTreeSet<String>` held for up to
/// `MAX_DEBOUNCE_HOLD`, so a `git checkout` across a large tree grew it without
/// limit for ten seconds of churn — bounded only by how fast the tree changed.
///
/// The cap collapses rather than drops. Past this many paths the itemised list
/// has stopped being cheaper than re-walking the tree, and the root entry the
/// drain already expands covers every one of them plus anything the buffer had
/// not yet been told about. Dropping entries here would lose edits with nothing
/// recording the loss; collapsing loses only the itemisation.
const MAX_DEBOUNCE_PATHS: usize = 4_096;

/// How many watcher events may sit unread before the queue is treated as
/// overflowed.
///
/// K-B2. The notify-to-thread channel was `std::sync::mpsc::channel()` —
/// unbounded — so during a large `git checkout` it grew for as long as the
/// producer outran the consumer, with no ceiling and nothing recording that it
/// had. Bounding it is only half the fix: the send must also never *block*,
/// because the notify thread is the one the OS delivers to, and stalling it is
/// how events get dropped in the first place. So the send is a `try_send`, and
/// a refusal is recorded and answered with a whole-tree rescan — the same
/// answer the kernel's own "I dropped events" notice already gets (K-A3).
const WATCH_QUEUE_CAPACITY: usize = 4_096;

/// Dropping a notify watcher can only signal its backend thread to stop.
/// Await callback-channel disconnection for this long before recording that
/// the final event set is unknown and must be recovered by a durable rescan.
const WATCH_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

struct DebounceBuffer {
    debounce: Duration,
    pending: BTreeSet<String>,
    last_event: Option<Instant>,
    oldest_pending: Option<Instant>,
    /// What `pending` collapses to once it passes [`MAX_DEBOUNCE_PATHS`].
    ///
    /// Required rather than optional: a buffer with nowhere to collapse to
    /// could only enforce the cap by discarding paths, and a silently discarded
    /// edit is the failure this cap exists to prevent.
    collapse_to: Vec<String>,
    /// Set once `pending` has collapsed, cleared when the batch flushes.
    ///
    /// Sticky on purpose: a whole-tree rescan already covers anything that
    /// arrives before the flush, so continuing to itemise paths after the
    /// collapse is pure cost — and it is exactly the churn that caused the
    /// collapse, so it is cost paid at the worst moment.
    collapsed: bool,
    /// Paths with no ignore verdict yet, each with how many releases have
    /// asked again. Held here, not queued and not dropped: queued, an ignored
    /// file caught mid-rename would be indexed; dropped, a source caught
    /// mid-save would be lost. Holding them in the batch gives them its clock,
    /// its busy signal and its flush on stop; [`release_batch`] asks again.
    unsettled: BTreeMap<String, Held>,
    /// The order the next newly held path is given.
    next_held: u64,
}

/// A path held for a verdict: how many releases have asked again, and when
/// it was first held, as an order. A release asks the fewest-asked first and,
/// among those, the longest-held; a path carried over unasked keeps both, so
/// it goes ahead of every later arrival and is reached however many come.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
    rechecks: u32,
    order: u64,
}

/// What one release of the [`DebounceBuffer`] hands over.
#[derive(Debug, Default, PartialEq, Eq)]
struct Batch {
    /// Paths to deliver.
    paths: Vec<String>,
    /// Paths held for a verdict, with their recheck counts and order, for
    /// [`release_batch`] to ask again.
    unsettled: BTreeMap<String, Held>,
}

impl DebounceBuffer {
    fn new(debounce: Duration, collapse_to: Vec<String>) -> Self {
        Self {
            debounce,
            pending: BTreeSet::new(),
            last_event: None,
            oldest_pending: None,
            collapse_to,
            collapsed: false,
            unsettled: BTreeMap::new(),
            next_held: 0,
        }
    }

    fn push<I, S>(&mut self, paths: I, now: Instant)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        // A fully-filtered batch carries no work, so it must not move either
        // clock: continuous gitignored churn would otherwise reset the
        // silence timer forever and starve real edits behind the noise.
        let admitted: Vec<String> = paths.into_iter().map(Into::into).collect();
        if admitted.is_empty() {
            return;
        }
        if self.oldest_pending.is_none() {
            self.oldest_pending = Some(now);
        }
        if self.collapsed {
            // The rescan already covers whatever this batch names. Record that
            // the tree is still moving, and nothing else.
            self.last_event = Some(now);
            return;
        }
        // A settled admission supersedes a hold for the same path.
        for path in &admitted {
            self.unsettled.remove(path);
        }
        self.pending.extend(admitted);
        self.collapse_if_over_cap();
        self.last_event = Some(now);
    }

    /// [`Self::push`] what one event queues, and hold what it could not yet
    /// judge.
    fn absorb(&mut self, paths: WatchPaths, now: Instant) {
        self.push(paths.queue, now);
        for path in paths.hold {
            self.hold(path, 0, now);
        }
    }

    /// Hold `path` for a verdict until the next release, keeping the larger of
    /// its recorded and given recheck counts so a repeated event never resets
    /// it. A held path starts the batch's clocks but never restarts the quiet
    /// window: an entry that keeps moving must not hold back the edits batched
    /// with it, which is the same starvation `push` refuses to filtered noise.
    fn hold(&mut self, path: String, rechecks: u32, now: Instant) {
        let order = self.next_held;
        self.next_held = self.next_held.wrapping_add(1);
        self.carry(path, Held { rechecks, order }, now);
    }

    /// [`Self::hold`] a path a release has already held, keeping its order.
    fn carry(&mut self, path: String, held: Held, now: Instant) {
        if self.oldest_pending.is_none() {
            self.oldest_pending = Some(now);
        }
        if self.last_event.is_none() {
            self.last_event = Some(now);
        }
        // Collapsed, the rescan already covers it; pending, it is delivered.
        if self.collapsed || self.pending.contains(&path) {
            return;
        }
        let entry = self.unsettled.entry(path).or_insert(held);
        entry.rechecks = entry.rechecks.max(held.rechecks);
        entry.order = entry.order.min(held.order);
        self.collapse_if_over_cap();
    }

    fn collapse_if_over_cap(&mut self) {
        if self.pending.len() + self.unsettled.len() > MAX_DEBOUNCE_PATHS {
            self.pending = self.collapse_to.iter().cloned().collect();
            self.unsettled.clear();
            self.collapsed = true;
        }
    }

    fn take_batch(&mut self) -> Batch {
        self.last_event = None;
        self.oldest_pending = None;
        self.collapsed = false;
        Batch {
            paths: std::mem::take(&mut self.pending).into_iter().collect(),
            unsettled: std::mem::take(&mut self.unsettled),
        }
    }

    /// Everything held, regardless of how long it has been held.
    ///
    /// The timers exist to coalesce churn into fewer batches; on the way out
    /// there is no later batch to coalesce into, so waiting for one is waiting
    /// for something that will not happen. Used only by the stop paths.
    fn flush(&mut self) -> Option<Batch> {
        if !self.holds_paths() {
            return None;
        }
        Some(self.take_batch())
    }

    fn holds_paths(&self) -> bool {
        !self.pending.is_empty() || !self.unsettled.is_empty()
    }

    fn take_ready(&mut self, now: Instant) -> Option<Batch> {
        let last_event = self.last_event?;
        if !self.holds_paths() {
            return None;
        }
        let quiet_long_enough = now.saturating_duration_since(last_event) >= self.debounce;
        let held_too_long = self
            .oldest_pending
            .is_some_and(|oldest| now.saturating_duration_since(oldest) >= MAX_DEBOUNCE_HOLD);
        if !quiet_long_enough && !held_too_long {
            return None;
        }
        Some(self.take_batch())
    }
}

/// The paths a released batch delivers, or `None` when it delivers nothing.
///
/// Every held path is asked again. A verdict now settled delivers or drops it.
/// One still unsettled goes back into `buffer` with one more recheck counted,
/// so its next chance comes a debounce window later: a bounded retry spaced by
/// that window, not a growing backoff. The last asking — after
/// [`MAX_UNSETTLED_RECHECKS`], or when `last_chance` says the watcher is
/// stopping and no later release will come — is [`Attempt::Last`]: it
/// tolerates sibling churn, and a path that still has no answer is dropped
/// with a warning, never queued. A release spends at most [`RECHECK_BUDGET`]
/// asking, fewest-asked and longest-held first (see [`Held`]). The paths an
/// ordinary release did not reach stay held as they were, with no recheck
/// counted and their place kept, so they go ahead of every later arrival at
/// the next release: every held path is reached. Stopping drops the
/// ones it did not reach and names them the same way.
fn release_batch(
    root: &Path,
    batch: Option<Batch>,
    cache: &mut IgnoreVerdictCache,
    buffer: &mut DebounceBuffer,
    last_chance: bool,
) -> Option<Vec<String>> {
    let Batch {
        mut paths,
        unsettled,
    } = batch?;
    let now = Instant::now();
    let deadline = now + RECHECK_BUDGET;
    let mut rechecked = false;
    let mut unasked = Vec::new();
    let mut carried = 0usize;
    let mut unsettled: Vec<(String, Held)> = unsettled.into_iter().collect();
    unsettled.sort_by_key(|(_, held)| (held.rechecks, held.order));
    for (path, held) in unsettled {
        if Instant::now() >= deadline {
            if last_chance {
                unasked.push(path);
            } else {
                buffer.carry(path, held, now);
                carried += 1;
            }
            continue;
        }
        let rechecks = held.rechecks.saturating_add(1);
        let attempt = if last_chance || rechecks >= MAX_UNSETTLED_RECHECKS {
            Attempt::Last
        } else {
            Attempt::MayHold
        };
        match admitted_watch_path(root, Path::new(&path), cache, attempt) {
            Admission::Queue(admitted) => {
                paths.push(admitted);
                rechecked = true;
            }
            Admission::Hold(still) => buffer.carry(
                still,
                Held {
                    rechecks,
                    order: held.order,
                },
                now,
            ),
            Admission::Refuse => {}
        }
    }
    if carried > 0 {
        debug!(
            "{carried} held path(s) were not asked again within {RECHECK_BUDGET:?}; they stay \
             held for the next release"
        );
    }
    if !unasked.is_empty() {
        warn!(
            "the watcher is stopping and {} held path(s) with no ignore verdict were not asked \
             again within {RECHECK_BUDGET:?}; they are dropped, not queued: {:?}",
            unasked.len(),
            &unasked[..unasked.len().min(16)]
        );
    }
    if rechecked {
        paths.sort();
        paths.dedup();
    }
    (!paths.is_empty()).then_some(paths)
}

#[derive(Default)]
struct BacklogState {
    /// Raw events offered to the channel and not yet folded into the debounce
    /// buffer.
    queued: std::sync::atomic::AtomicUsize,
    /// The debounce buffer holds paths it has not delivered. They are not in
    /// the store's pending queue until the callback runs, up to `DEBOUNCE` (or
    /// `MAX_DEBOUNCE_HOLD`) after the edit, so the store alone cannot say the
    /// tree is still moving.
    holding: AtomicBool,
}

/// Whether the watcher has events the store's pending queue does not yet show.
///
/// Shared between the OS callback, the consumer thread and a reader (the
/// daemon's post-drain verification, which skips a tree walk whose verdict the
/// next drain would discard). A reader that sees `false` has proof only that no
/// event was in flight at that instant, not that none will arrive.
#[derive(Clone, Default)]
pub struct WatchBacklog(Arc<BacklogState>);

impl WatchBacklog {
    /// True while an event is in the channel or held by the debounce.
    pub fn is_busy(&self) -> bool {
        self.0.holding.load(Ordering::SeqCst) || self.0.queued.load(Ordering::SeqCst) > 0
    }

    /// Record that the consumer folded one event into `buffer`. `holding` is
    /// stored before `queued` drops, so the two never read idle in between.
    fn event_consumed(&self, buffer: &DebounceBuffer) {
        self.0.holding.store(buffer.holds_paths(), Ordering::SeqCst);
        self.0.queued.fetch_sub(1, Ordering::SeqCst);
    }

    /// Stand in for one raw event the OS has offered and the consumer has not
    /// yet folded in, so a test can hold the backlog busy deterministically.
    #[cfg(all(test, unix))]
    pub(crate) fn pretend_event_in_flight(&self, in_flight: bool) {
        if in_flight {
            self.0.queued.fetch_add(1, Ordering::SeqCst);
        } else {
            self.0.queued.fetch_sub(1, Ordering::SeqCst);
        }
    }

    fn buffer_changed(&self, buffer: &DebounceBuffer) {
        self.0.holding.store(buffer.holds_paths(), Ordering::SeqCst);
    }
}

/// Configured watcher strategy for `devmap serve`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WatchMode {
    /// Use native OS file watching (pruned non-recursive on Linux) with
    /// automatic fallback to read-only metadata polling on watch-limit
    /// exhaustion (`ENOSPC`/`EMFILE`), budget overflow, or macOS fseventsd
    /// degradation.
    #[default]
    Auto,
    /// Require native OS file watching; fail fast on watch startup errors or
    /// explicit budget exhaustion instead of falling back to polling.
    Native,
    /// Skip OS file watching entirely and use read-only `PathPolicy`-aware
    /// metadata polling (`FallbackState`) immediately.
    Poll,
}

impl WatchMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Native => "native",
            Self::Poll => "poll",
        }
    }
}

impl std::fmt::Display for WatchMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for WatchMode {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "native" => Ok(Self::Native),
            "poll" => Ok(Self::Poll),
            other => Err(format!(
                "invalid watch mode {other:?}; expected one of: auto, native, poll"
            )),
        }
    }
}

/// Runtime configuration for the daemon file watcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WatchConfig {
    pub mode: WatchMode,
    /// Optional explicit per-daemon watch-descriptor cap. When `None` on Linux
    /// in [`WatchMode::Auto`], a safe default is derived from
    /// `fs.inotify.max_user_watches`.
    pub max_watch_dirs: Option<usize>,
}

/// Point-in-time health snapshot of the daemon's file watcher, attached to IPC
/// `status` responses under `"watcher"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherHealthSnapshot {
    /// Active watcher mode: `"native"` or `"poll"`.
    pub mode: String,
    /// Number of directories currently registered with the OS watcher (0 in poll mode).
    pub watched_dirs: usize,
    /// Effective per-daemon watch-descriptor budget (`null` when unbounded).
    pub max_watch_dirs: Option<usize>,
    /// Reason polling fallback is active, or `null` when healthy native watching is active.
    pub degraded_reason: Option<String>,
}

impl Default for WatcherHealthSnapshot {
    fn default() -> Self {
        Self {
            mode: "native".to_string(),
            watched_dirs: 0,
            max_watch_dirs: None,
            degraded_reason: None,
        }
    }
}

/// Thread-safe live watcher health state shared between the watcher loop and
/// the daemon IPC `status` handler.
#[derive(Debug, Default)]
pub struct WatcherHealthState {
    inner: Mutex<WatcherHealthSnapshot>,
}

impl WatcherHealthState {
    pub fn snapshot(&self) -> WatcherHealthSnapshot {
        crate::lock_recover(&self.inner).clone()
    }

    pub fn set_native(&self, watched_dirs: usize, max_watch_dirs: Option<usize>) {
        let mut guard = crate::lock_recover(&self.inner);
        guard.mode = "native".to_string();
        guard.watched_dirs = watched_dirs;
        guard.max_watch_dirs = max_watch_dirs;
        guard.degraded_reason = None;
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub fn set_watched_dirs(&self, watched_dirs: usize) {
        let mut guard = crate::lock_recover(&self.inner);
        guard.watched_dirs = watched_dirs;
    }

    pub fn set_poll(&self, max_watch_dirs: Option<usize>, reason: impl Into<String>) {
        let mut guard = crate::lock_recover(&self.inner);
        guard.mode = "poll".to_string();
        guard.watched_dirs = 0;
        guard.max_watch_dirs = max_watch_dirs;
        guard.degraded_reason = Some(reason.into());
    }
}

pub struct WatcherHandle {
    watcher: Arc<Mutex<Option<RecommendedWatcher>>>,
    stop: Option<Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
    health: Arc<WatcherHealthState>,
}

impl WatcherHandle {
    pub fn health(&self) -> WatcherHealthSnapshot {
        self.health.snapshot()
    }

    fn stop_and_join(&mut self) -> anyhow::Result<()> {
        // Request provider shutdown before asking the consumer to flush.
        // notify's Linux/Windows drops do not join their worker, so dropping
        // this handle is not itself proof that the callbacks have stopped.
        crate::lock_recover(&self.watcher).take();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("file watcher thread panicked"))?;
        }
        Ok(())
    }

    pub fn shutdown(mut self) -> anyhow::Result<()> {
        self.stop_and_join()
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        if let Err(error) = self.stop_and_join() {
            warn!("failed to stop file watcher cleanly: {error}");
        }
    }
}

/// The sentinel path enqueued when git's HEAD or refs move.
///
/// A real path would be re-extracted; this is not a file to extract, it is a
/// statement that the *whole* generation may describe a tree that no longer
/// exists. The daemon recognises it, drops it from the extraction set, and
/// forces a full rebuild.
pub const GIT_HEAD_SENTINEL: &str = "\u{0}devmap:git-head-changed";

/// Whether this path is git telling us the checkout moved. (B5)
///
/// `.git/` is a dotted directory and `is_ignored_path` prunes it, which is
/// correct for indexing and wrong for *noticing*: a commit, branch switch,
/// rebase or stash changes what the index should contain while touching no
/// watched file, so the daemon never woke at all. Without this the clean-room
/// design reproduces exactly the staleness the rewrite exists to fix.
///
/// Deliberately narrow. `.git/` churns constantly — object writes, index
/// updates, lock files — and admitting it wholesale would wake the daemon on
/// every `git status`. Only the files that define *which commit is checked
/// out* qualify:
///
/// - `HEAD` — the symbolic ref, rewritten by checkout and rebase
/// - `refs/**` — loose refs, rewritten by commit and reset
/// - `packed-refs` — the packed form of the same, rewritten by gc and clone
///
/// `.git/index` is excluded on purpose: it changes on `git add` with no change
/// to the working tree, and the working tree is what the graph describes.
#[cfg(test)]
fn is_git_ref_event(root: &Path, path: &Path) -> anyhow::Result<bool> {
    let mut warned = false;
    is_git_ref_event_with(root, path, &mut warned)
}

fn is_git_ref_event_with(
    root: &Path,
    path: &Path,
    warned_broken_git: &mut bool,
) -> anyhow::Result<bool> {
    let dirs = match git_metadata(root) {
        Ok(Some(metadata)) => {
            *warned_broken_git = false;
            vec![metadata.git_dir, metadata.common_dir]
        }
        Ok(None) => {
            *warned_broken_git = false;
            vec![root.join(".git")]
        }
        Err(error) => {
            if !*warned_broken_git {
                *warned_broken_git = true;
                warn!(
                    "cannot resolve Git metadata for {root:?}: {error}; falling back to local .git ref matching"
                );
            }
            vec![root.join(".git")]
        }
    };
    Ok(dirs.iter().any(|dir| {
        let Ok(relative) = path.strip_prefix(dir) else {
            return false;
        };
        // Through the walk's own key: on Unix `refs\heads\main` is one file
        // name, and git refuses `\` in a ref name, so it is not a ref.
        let Ok(relative) = repo_relative_key(&relative.to_string_lossy()) else {
            return false;
        };
        !relative.ends_with(".lock")
            && (relative == "HEAD" || relative == "packed-refs" || relative.starts_with("refs/"))
    }))
}

/// What [`admitted_watch_path`] decided about one watched path.
#[derive(Debug, PartialEq, Eq)]
enum Admission {
    /// Queue this entry.
    Queue(String),
    /// No ignore verdict yet: the debounce buffer holds this entry and
    /// [`release_batch`] asks again. Returned, not handed over on the side, so
    /// no caller can lose it.
    Hold(String),
    /// Nothing to index here: a settled fact about the path, or a last answer
    /// that was still no answer.
    Refuse,
}

/// How [`admitted_watch_path`] treats a path whose ignore verdict is
/// [`IgnoreVerdict::Unsettled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// [`Admission::Hold`] it, to be asked again at the next release.
    MayHold,
    /// The last time of asking: read sibling churn as
    /// [`SiblingChurn::Tolerated`], and refuse a path still unsettled, with a
    /// warning that names it.
    Last,
}

/// What one watched path becomes: a queue entry, a held entry, or nothing.
///
/// [`Admission::Refuse`] is a positive claim — "this path is not work" — so it
/// must never be the answer given when the question could not be answered.
/// That is why this returns no `Result`: the caller had an `Err` arm that
/// logged and returned nothing, which spelled "the ignore check failed"
/// exactly like "the ignore check said ignore", and a `warn!` nobody reads was
/// all that separated a frozen index from a quiet one. A check that could not
/// run still queues; one that ran and could not settle is held.
fn admitted_watch_path(
    root: &Path,
    path: &Path,
    ignore_cache: &mut IgnoreVerdictCache,
    attempt: Attempt,
) -> Admission {
    let Ok(relative) = path.strip_prefix(root) else {
        return Admission::Refuse;
    };
    // A name whose bytes are not UTF-8 cannot be a queue entry: the pending
    // queue is keyed by `String` and so is every stored extraction. Lossy
    // conversion does not produce this path, it produces a *different* one —
    // `U+FFFD` where the bytes were — naming a file that does not exist. The
    // drain then took its `!exists()` branch and recorded a **deletion** of a
    // path nothing had ever indexed, so an edit to a real file arrived at the
    // store as the removal of an imaginary one and the real file went
    // unindexed with nothing saying so.
    //
    // Refused and named instead, which is what `collect_sources_with_report`
    // already answers for the same name (`DiscoverySkipReason::NonUtf8Path`)
    // and what the connect-time sweep already logs. `Refuse` is honest here in a
    // way it would not be for an undecidable ignore verdict: this is a settled
    // fact about the name, not a check that failed to run, and no retry can
    // change it.
    let (Some(absolute), Some(relative)) = (path.to_str(), relative.to_str()) else {
        warn!(
            "watcher skipped unrepresentable non-UTF-8 path {path:?}; it cannot be a \
             queue entry and is absent from the graph — this is a refusal, not a \
             clean tree"
        );
        return Admission::Refuse;
    };
    // The key discovery would store this name under, from the one function
    // that decides it. On Unix `\` is a byte of a name: folding it made
    // `src/a\b.py` classify as the real `src/a/b.py` and be queued. Discovery
    // refuses that name with a reason, so the watcher refuses it too and says
    // so — like the non-UTF-8 case above, a settled fact about the name.
    let relative = match repo_relative_key(relative) {
        Ok(key) => key,
        Err(reason) => {
            warn!(
                "watcher skipped {path:?}: {reason}; it is absent from the graph — this \
                 is a refusal, not a clean tree"
            );
            return Admission::Refuse;
        }
    };
    let metadata = std::fs::metadata(path);
    let is_dir = metadata.as_ref().is_ok_and(|metadata| metadata.is_dir());
    let policy_excluded = {
        let policy = ignore_cache.path_policy(root);
        if is_dir {
            policy.evaluate_dir(&relative).is_some()
        } else {
            policy.is_excluded(&relative)
        }
    };
    if policy_excluded {
        refused_watch_path("policy_excluded", path);
        return Admission::Refuse;
    }
    // Fail *open* when the check cannot run, for the reason
    // `head_differs_from_last_generation` already states: a redundant
    // re-extract costs time, a dropped one costs correctness. The undecidable
    // cases are real — a symlink loop, a parent that lost `+x`, a stale handle
    // on a network mount — and the store's queue is where an unresolvable path
    // becomes visible (it is retried, then quarantined), not this filter.
    //
    // A check that ran and could not settle is different. Unsettled means
    // every walk missed the path while something it read moved; a walk misses
    // a file no rule names only while that file is itself moving, so most
    // unsettled paths are ignored files in a busy directory. Queued, they
    // were indexed. So the path is held and asked again, the last time
    // tolerating sibling churn, and if even that has no answer it is dropped
    // with a warning — never queued.
    let churn = match attempt {
        Attempt::MayHold => SiblingChurn::Disturbs,
        Attempt::Last => SiblingChurn::Tolerated,
    };
    let ignored = match ignore_cache.check_with(root, path, is_dir, churn) {
        Ok(Some(ignored)) => ignored,
        Ok(None) => match attempt {
            Attempt::MayHold => return Admission::Hold(absolute.to_string()),
            Attempt::Last => {
                warn!(
                    "{path:?} kept moving through every ignore check, even reading changes \
                     beside it as churn; dropping it rather than queueing what is most likely \
                     an ignored file"
                );
                refused_watch_path("unsettled", path);
                return Admission::Refuse;
            }
        },
        Err(error) => {
            warn!(
                "cannot evaluate ignore rules for {path:?}; queueing it rather than \
                 mistaking a check that could not run for one that said `ignore`: {error}"
            );
            false
        }
    };
    if ignored {
        refused_watch_path("ignored", path);
        return Admission::Refuse;
    }
    match metadata {
        Ok(metadata)
            if metadata.is_dir()
                || ignore_cache
                    .path_policy(root)
                    .evaluate(&relative)
                    .is_indexable() =>
        {
            Admission::Queue(absolute.to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // Removed files and directories no longer have metadata. Admit
            // them so deletion reconciliation can remove previously indexed
            // descendants; the daemon re-checks indexability and scope.
            Admission::Queue(absolute.to_string())
        }
        Err(error) => {
            // An unknown file type can also be an unreadable directory whose
            // indexed descendants changed. Let the durable drain classify and
            // retry it instead of discarding an observed change here.
            warn!("cannot inspect watched path {path:?}; queueing it for retry: {error}");
            Admission::Queue(absolute.to_string())
        }
        Ok(_) => {
            refused_watch_path("not_indexable", path);
            Admission::Refuse
        }
    }
}

/// Record, when diagnostics are on, why the watcher refused to queue a path.
fn refused_watch_path(reason: &str, path: &Path) {
    if crate::diag::enabled() {
        crate::diag::event("t2_refused", &format!("{reason} {path:?}"));
    }
}

/// The queue entry that asks for a whole-tree rescan.
///
/// Not a new control token: the repository root already *is* the store's
/// spelling for this — "the root itself: a whole-tree rescan the drain expands"
/// (`classify_pending_entry`) — and the drain expands a queued directory into a
/// full discovery pass with deletion reconciliation. Reusing it means a lost
/// coverage notice also makes `pending_count` non-zero, so `status` answers
/// `is_fresh: false` until the rescan has actually run.
pub(crate) fn whole_tree_rescan(root: &Path) -> Vec<String> {
    vec![root.to_string_lossy().into_owned()]
}

/// Whether an event is the OS reporting that a directory itself was modified,
/// as opposed to created, removed or renamed.
///
/// The Windows backend of `notify` watches `FILE_NOTIFY_CHANGE_LAST_WRITE` and
/// maps `FILE_ACTION_MODIFIED` to `Modify(Any)` for whatever path it names
/// (`notify-6.1.1/src/windows.rs`), and a directory whose last-write time moved
/// because a child was created or written is such a path. Admitted, it queued
/// the directory (`src`) after the child's own event: CI saw `src` pending once
/// the control file had drained and the daemon had stopped (that the directory
/// report arrives after the drain is inferred from that, not observed). The
/// child's own event is the information; the parent's is a duplicate of it.
/// Create, remove and rename of a directory are not touched by this.
fn is_directory_self_modify(kind: &EventKind, is_dir: bool) -> bool {
    is_dir
        && matches!(
            kind,
            EventKind::Modify(
                ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Metadata(_) | ModifyKind::Other
            )
        )
}

/// What one watcher event asks of the debounce buffer.
#[derive(Debug, Default, PartialEq, Eq)]
struct WatchPaths {
    /// Entries to queue.
    queue: Vec<String>,
    /// Entries with no ignore verdict yet, for the buffer to hold and ask
    /// again. Part of the answer rather than a side channel, so a caller that
    /// queues an event's paths cannot drop these by forgetting a second step.
    hold: Vec<String>,
}

impl WatchPaths {
    fn queued(queue: Vec<String>) -> Self {
        Self {
            queue,
            hold: Vec::new(),
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.queue.is_empty() && self.hold.is_empty()
    }

    /// The same paths, with the queue passed through `filter`; held paths are
    /// not queue entries yet, so no queue filter applies to them.
    fn filter_queue(self, filter: impl FnOnce(Vec<String>) -> Vec<String>) -> Self {
        Self {
            queue: filter(self.queue),
            hold: self.hold,
        }
    }
}

/// An event that queues exactly these paths and holds none.
#[cfg(test)]
impl PartialEq<Vec<String>> for WatchPaths {
    fn eq(&self, other: &Vec<String>) -> bool {
        self.hold.is_empty() && &self.queue == other
    }
}

/// The paths one watcher event asks the daemon to re-examine.
///
/// Split out of the receive loop so each class of event can be asserted
/// directly: the loop itself is driven by the OS, and the notices that matter
/// most here are exactly the ones a test cannot make the kernel emit on demand.
fn watch_event_paths(
    root: &Path,
    event: notify::Event,
    ignore_cache: &mut IgnoreVerdictCache,
) -> WatchPaths {
    // The OS telling us it dropped events is the one notice that must never be
    // filtered, and it arrives shaped like nothing else: `EventKind::Other`
    // carrying `Flag::Rescan` and *no paths at all*
    // (`notify-6.1.1/src/fsevent.rs:114-123` for FSEvents `MUST_SCAN_SUBDIRS`,
    // `src/inotify.rs:208-209` for `Q_OVERFLOW`). It therefore fell into the
    // catch-all below and was discarded — after which `pending_count` stayed 0,
    // `status` answered `is_fresh: true`, and every later query was served from
    // a generation missing an arbitrary, unknowable subset of the edits. Since
    // `reconcile_connect_time` is the only full sweep and runs once at startup,
    // that gap persisted until the daemon restarted.
    if event.need_rescan() {
        warn!(
            "the OS reported dropped filesystem events for {root:?} \
             ({:?}); requesting a whole-tree rescan",
            event.info().unwrap_or("no detail")
        );
        return WatchPaths::queued(whole_tree_rescan(root));
    }
    if matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    ) {
        let kind = event.kind;
        let mut paths = WatchPaths::default();
        for path in event.paths {
            if ignore_cache.observe_rule_event(&path) {
                // Rules can expose or hide files without touching source.
                paths.queue.extend(whole_tree_rescan(root));
                continue;
            }
            // Checked before the ignore rules, because `.git/` is pruned by
            // them and this is the one thing inside it the daemon has to see.
            match is_git_ref_event_with(root, &path, &mut ignore_cache.warned_broken_git_metadata) {
                Ok(true) => {
                    paths.queue.push(GIT_HEAD_SENTINEL.to_string());
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    warn!("cannot resolve Git metadata for {root:?}: {error}; requesting rescan");
                    paths.queue.extend(whole_tree_rescan(root));
                    continue;
                }
            }
            // Only Windows reports a directory as modified because of what
            // changed inside it; elsewhere such an event is a real change to
            // the directory (a mode that lost `+x`) and stays admitted.
            if cfg!(windows) && is_directory_self_modify(&kind, path.is_dir()) {
                continue;
            }
            match admitted_watch_path(root, &path, ignore_cache, Attempt::MayHold) {
                Admission::Queue(entry) => paths.queue.push(entry),
                Admission::Hold(entry) => paths.hold.push(entry),
                Admission::Refuse => {}
            }
        }
        paths
    } else {
        WatchPaths::default()
    }
}

/// The paths a watcher *error* asks the daemon to re-examine.
///
/// Also lost coverage, and treated the same way. `ErrorKind::MaxFilesWatch`
/// ("OS file watch limit reached") means whole subtrees are no longer watched
/// at all; the others mean this watcher no longer knows what it is seeing.
/// Logging and continuing left the daemon reporting fresh about a tree it had
/// stopped watching.
fn watch_error_paths(root: &Path, error: &notify::Error) -> Vec<String> {
    warn!("watch error ({error:?}); requesting a whole-tree rescan of {root:?}");
    whole_tree_rescan(root)
}

/// Hand one raw notify event to the consumer thread, or record that it could
/// not be handed over.
///
/// Never blocks. This runs on the thread notify delivers to, and blocking it is
/// precisely what makes the OS drop events — so a full queue is a *refusal*,
/// and `overflowed` is what keeps that refusal from passing for a quiet tree.
/// The flag is a plain `bool` because there is nothing to order against it: the
/// consumer's answer is the same whether one event was refused or a million.
///
/// Split out of the closure so the refusal can be produced deterministically:
/// staging it through the real OS means racing a real `git checkout` against a
/// real consumer, which the suite cannot schedule.
fn offer_watch_event(
    tx: &std::sync::mpsc::SyncSender<notify::Result<notify::Event>>,
    overflowed: &AtomicBool,
    backlog: &WatchBacklog,
    event: notify::Result<notify::Event>,
) {
    if crate::diag::enabled() {
        crate::diag::event("t1_raw", &format!("{event:?}"));
    }
    // Counted before the send so the consumer's decrement can never run first.
    backlog.0.queued.fetch_add(1, Ordering::SeqCst);
    if tx.try_send(event).is_err() {
        backlog.0.queued.fetch_sub(1, Ordering::SeqCst);
        if crate::diag::enabled() {
            crate::diag::event("overflow_refused", "");
        }
        overflowed.store(true, Ordering::SeqCst);
    }
}

/// The watcher's consumer loop: debounce, answer refusals, deliver batches.
///
/// `debounce` is a parameter rather than the constant so a test can drive the
/// loop on events alone instead of on elapsed time.
#[cfg(target_os = "macos")]
const FSEVENTS_CANARY_TTL: Duration = Duration::from_secs(15);
#[cfg(target_os = "macos")]
const FSEVENTS_CANARY_WAIT: Duration = Duration::from_millis(400);
const FALLBACK_MIN_INTERVAL: Duration = Duration::from_millis(250);
const FALLBACK_MAX_INTERVAL: Duration = Duration::from_secs(30);
const FALLBACK_DEDUP_TTL: Duration = Duration::from_secs(15);
const WATCH_LOOP_POLL_SLICE: Duration = Duration::from_millis(250);

struct FallbackState {
    enabled: bool,
    /// Set by the caller rather than by the canary. Only the macOS canary
    /// re-check reads it: a forced fallback is never disengaged by a healthy
    /// canary. Elsewhere nothing disengages the fallback, so nothing reads it.
    #[cfg(target_os = "macos")]
    force: bool,
    snapshot: Option<MetadataSnapshot>,
    next_scan_at: Instant,
    delivered_stamps: HashMap<PathBuf, (Option<FileMetaStamp>, Instant)>,
    warned_broken_git: bool,
    #[cfg(target_os = "macos")]
    last_canary_check: Instant,
}

impl FallbackState {
    #[cfg(test)]
    fn disabled() -> Self {
        Self {
            enabled: false,
            #[cfg(target_os = "macos")]
            force: false,
            snapshot: None,
            next_scan_at: Instant::now(),
            delivered_stamps: HashMap::new(),
            warned_broken_git: false,
            #[cfg(target_os = "macos")]
            last_canary_check: Instant::now(),
        }
    }

    fn initial(root: &Path, force: bool, initial_snapshot: Option<MetadataSnapshot>) -> Self {
        let enabled = force || fseventsd_is_degraded();
        let snapshot = if enabled {
            initial_snapshot.or_else(|| {
                let policy = PathPolicy::for_root(root);
                let (_never_tx, never_rx) = channel();
                let mut stop = false;
                MetadataSnapshot::capture(root, &policy, &never_rx, &mut stop)
            })
        } else {
            None
        };
        if enabled {
            info!("engaging read-only metadata fallback watcher for {root:?} (force={force})");
            if crate::diag::enabled() {
                crate::diag::event("fallback_state", &format!("engaged=true force={force}"));
            }
        }
        Self {
            enabled,
            #[cfg(target_os = "macos")]
            force,
            snapshot,
            next_scan_at: Instant::now() + FALLBACK_MIN_INTERVAL,
            delivered_stamps: HashMap::new(),
            warned_broken_git: false,
            #[cfg(target_os = "macos")]
            last_canary_check: Instant::now(),
        }
    }

    fn filter_admitted(&mut self, root: &Path, admitted: Vec<String>) -> Vec<String> {
        if !self.enabled || admitted.is_empty() {
            return admitted;
        }
        let now = Instant::now();
        if self.delivered_stamps.len() > 1024 {
            self.delivered_stamps
                .retain(|_, (_, at)| now.saturating_duration_since(*at) < FALLBACK_DEDUP_TTL);
        }
        let mut kept = Vec::with_capacity(admitted.len());
        for path_str in admitted {
            if path_str == GIT_HEAD_SENTINEL {
                kept.push(path_str);
                continue;
            }
            let p = Path::new(&path_str);
            if p == root
                || is_ignore_rule_file(p)
                || is_git_ref_event_with(root, p, &mut self.warned_broken_git).unwrap_or(false)
            {
                kept.push(path_str);
                continue;
            }
            let stamp = stat_stamp(p);
            if let Some((prev_stamp, recorded_at)) = self.delivered_stamps.get(p) {
                if now.saturating_duration_since(*recorded_at) < FALLBACK_DEDUP_TTL
                    && *prev_stamp == stamp
                {
                    continue;
                }
            }
            self.delivered_stamps.insert(p.to_path_buf(), (stamp, now));
            kept.push(path_str);
        }
        kept
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileMetaStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn stat_stamp(path: &Path) -> Option<FileMetaStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.is_dir() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileMetaStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
            ino: meta.ino(),
            ctime_sec: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(FileMetaStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

fn poll_stop(stop_rx: &std::sync::mpsc::Receiver<()>, stop_requested: &mut bool) -> bool {
    if !*stop_requested && stop_rx.try_recv().is_ok() {
        *stop_requested = true;
    }
    *stop_requested
}

#[derive(Debug, Default)]
struct MetadataSnapshot {
    source_files: HashMap<PathBuf, FileMetaStamp>,
    rule_files: HashMap<PathBuf, FileMetaStamp>,
    git_ref_files: HashMap<PathBuf, FileMetaStamp>,
}

impl MetadataSnapshot {
    fn capture(
        root: &Path,
        policy: &PathPolicy,
        stop_rx: &std::sync::mpsc::Receiver<()>,
        stop_requested: &mut bool,
    ) -> Option<Self> {
        let mut snap = Self::default();
        let walk_root = root.to_path_buf();
        let dir_policy = policy.clone();
        let walker = walk_builder_with_entry_filter(root, move |entry| {
            let path = entry.path();
            if path == walk_root {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| STATE_DIR_NAMES.contains(&name))
                {
                    return false;
                }
                if let Ok(rel) = path.strip_prefix(&walk_root) {
                    if let Ok(key) = repo_relative_key(&rel.to_string_lossy()) {
                        if dir_policy.evaluate_dir(&key).is_some() {
                            return false;
                        }
                    }
                }
                if is_cache_directory(path).unwrap_or(false) {
                    return false;
                }
            }
            true
        })
        .build();

        let mut inspected = 0usize;
        for result in walker {
            inspected += 1;
            if inspected.is_multiple_of(256) && poll_stop(stop_rx, stop_requested) {
                return None;
            }
            let Ok(entry) = result else {
                continue;
            };
            let path = entry.path();
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                for rule_name in [".gitignore", ".ignore", ".git", ".jj"] {
                    let candidate = path.join(rule_name);
                    if let Some(stamp) = stat_stamp(&candidate) {
                        snap.rule_files.insert(candidate, stamp);
                    }
                }
                continue;
            }
            let Ok(rel) = path.strip_prefix(root) else {
                continue;
            };
            let Some(rel_str) = rel.to_str() else {
                continue;
            };
            let Ok(key) = repo_relative_key(rel_str) else {
                continue;
            };
            if !policy.evaluate(&key).is_indexable() {
                continue;
            }
            if let Some(stamp) = stat_stamp(path) {
                snap.source_files.insert(path.to_path_buf(), stamp);
            }
        }

        if poll_stop(stop_rx, stop_requested) {
            return None;
        }

        if let Some(global_excludes) = global_excludes_path() {
            if let Some(stamp) = stat_stamp(&global_excludes) {
                snap.rule_files.insert(global_excludes, stamp);
            }
        }

        let mut git_dirs = BTreeSet::new();
        match git_metadata(root) {
            Ok(Some(meta)) => {
                git_dirs.insert(meta.git_dir);
                git_dirs.insert(meta.common_dir);
            }
            Ok(None) | Err(_) => {
                git_dirs.insert(root.join(".git"));
            }
        }

        for gdir in git_dirs {
            let exclude = gdir.join("info").join("exclude");
            if let Some(stamp) = stat_stamp(&exclude) {
                snap.rule_files.insert(exclude, stamp);
            }
            for surface in ["HEAD", "packed-refs"] {
                let candidate = gdir.join(surface);
                if let Some(stamp) = stat_stamp(&candidate) {
                    snap.git_ref_files.insert(candidate, stamp);
                }
            }
            let refs_dir = gdir.join("refs");
            if refs_dir.is_dir() {
                let mut stack = vec![refs_dir];
                while let Some(dir) = stack.pop() {
                    if poll_stop(stop_rx, stop_requested) {
                        return None;
                    }
                    let Ok(entries) = std::fs::read_dir(&dir) else {
                        continue;
                    };
                    for dir_entry in entries.flatten() {
                        inspected += 1;
                        if inspected.is_multiple_of(256) && poll_stop(stop_rx, stop_requested) {
                            return None;
                        }
                        let entry_path = dir_entry.path();
                        let Ok(ft) = dir_entry.file_type() else {
                            continue;
                        };
                        if ft.is_dir() {
                            stack.push(entry_path);
                        } else if !entry_path
                            .file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.ends_with(".lock"))
                        {
                            if let Some(stamp) = stat_stamp(&entry_path) {
                                snap.git_ref_files.insert(entry_path, stamp);
                            }
                        }
                    }
                }
            }
        }

        Some(snap)
    }
}

fn diff_stamp_maps(
    old: &HashMap<PathBuf, FileMetaStamp>,
    new: &HashMap<PathBuf, FileMetaStamp>,
    events: &mut Vec<notify::Event>,
) {
    for (path, new_stamp) in new {
        match old.get(path) {
            None => events.push(
                notify::Event::new(EventKind::Create(CreateKind::File)).add_path(path.clone()),
            ),
            Some(old_stamp) if old_stamp != new_stamp => events.push(
                notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.clone()),
            ),
            Some(_) => {}
        }
    }
    for path in old.keys() {
        if !new.contains_key(path) {
            events.push(
                notify::Event::new(EventKind::Remove(RemoveKind::File)).add_path(path.clone()),
            );
        }
    }
}

fn diff_snapshot_events(old: &MetadataSnapshot, new: &MetadataSnapshot) -> Vec<notify::Event> {
    let mut events = Vec::new();
    diff_stamp_maps(&old.source_files, &new.source_files, &mut events);
    diff_stamp_maps(&old.rule_files, &new.rule_files, &mut events);
    diff_stamp_maps(&old.git_ref_files, &new.git_ref_files, &mut events);
    events
}

fn adaptive_fallback_interval(scan_duration: Duration) -> Duration {
    scan_duration
        .saturating_mul(10)
        .clamp(FALLBACK_MIN_INTERVAL, FALLBACK_MAX_INTERVAL)
}

#[cfg(target_os = "macos")]
struct CanaryDirGuard(PathBuf);

#[cfg(target_os = "macos")]
impl Drop for CanaryDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "macos")]
fn run_fseventsd_canary() -> bool {
    let start = Instant::now();
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let raw_dir = std::env::temp_dir().join(format!(
        "devmap-fsevents-canary-{}-{nanos}",
        std::process::id()
    ));
    if std::fs::create_dir_all(&raw_dir).is_err() {
        return false;
    }
    let guard = CanaryDirGuard(raw_dir.clone());
    let canary_dir = raw_dir.canonicalize().unwrap_or(raw_dir);
    let (tx, rx) = channel::<notify::Result<notify::Event>>();
    let Ok(mut canary_watcher) = RecommendedWatcher::new(
        move |res| {
            let _ = tx.send(res);
        },
        Config::default(),
    ) else {
        return true;
    };
    if canary_watcher
        .watch(&canary_dir, RecursiveMode::NonRecursive)
        .is_err()
    {
        return true;
    }
    let probe_path = canary_dir.join("probe");
    let _ = std::fs::write(&probe_path, b"1");
    let half = FSEVENTS_CANARY_WAIT / 2;
    let deadline_first = Instant::now() + half;
    let deadline_final = Instant::now() + FSEVENTS_CANARY_WAIT;
    let mut nudged_second = false;
    let mut seen = false;
    loop {
        let now = Instant::now();
        if now >= deadline_final {
            break;
        }
        if !nudged_second && now >= deadline_first {
            nudged_second = true;
            let _ = std::fs::write(&probe_path, b"2");
        }
        let target = if nudged_second {
            deadline_final
        } else {
            deadline_first
        };
        let wait = target.saturating_duration_since(now);
        match rx.recv_timeout(wait) {
            Ok(Ok(event)) => {
                if event
                    .paths
                    .iter()
                    .any(|p| p.file_name().is_some_and(|n| n == "probe"))
                {
                    seen = true;
                    break;
                }
            }
            Ok(Err(_)) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    drop(canary_watcher);
    drop(guard);
    let degraded = !seen;
    if crate::diag::enabled() {
        crate::diag::event(
            "fsevents_canary",
            &format!(
                "degraded={degraded} elapsed_ms={}",
                start.elapsed().as_millis()
            ),
        );
    }
    degraded
}

#[cfg(target_os = "macos")]
fn fseventsd_is_degraded() -> bool {
    static CACHE: OnceLock<Mutex<Option<(Instant, bool)>>> = OnceLock::new();
    let lock = CACHE.get_or_init(|| Mutex::new(None));
    let mut guard = match lock.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some((checked_at, degraded)) = *guard {
        if checked_at.elapsed() < FSEVENTS_CANARY_TTL {
            return degraded;
        }
    }
    let degraded = run_fseventsd_canary();
    *guard = Some((Instant::now(), degraded));
    degraded
}

#[cfg(not(target_os = "macos"))]
fn fseventsd_is_degraded() -> bool {
    false
}

#[cfg(test)]
fn run_watch_loop<F: Fn(Vec<String>)>(
    root: &Path,
    rx: std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
    stop_rx: std::sync::mpsc::Receiver<()>,
    overflowed: &AtomicBool,
    backlog: &WatchBacklog,
    debounce: Duration,
    callback: F,
) {
    run_watch_loop_with_fallback(
        root,
        rx,
        stop_rx,
        overflowed,
        backlog,
        debounce,
        FallbackState::disabled(),
        IgnoreVerdictCache::default(),
        Arc::new(Mutex::new(None)),
        true,
        WatchConfig::default(),
        Arc::new(WatcherHealthState::default()),
        #[cfg(target_os = "linux")]
        None,
        callback,
    );
}

#[allow(clippy::too_many_arguments)]
fn run_watch_loop_with_fallback<F: Fn(Vec<String>)>(
    root: &Path,
    rx: std::sync::mpsc::Receiver<notify::Result<notify::Event>>,
    stop_rx: std::sync::mpsc::Receiver<()>,
    overflowed: &AtomicBool,
    backlog: &WatchBacklog,
    debounce: Duration,
    mut fallback: FallbackState,
    mut ignore_cache: IgnoreVerdictCache,
    watcher_slot: Arc<Mutex<Option<RecommendedWatcher>>>,
    mut watcher_active: bool,
    watch_config: WatchConfig,
    health: Arc<WatcherHealthState>,
    #[cfg(target_os = "linux")] mut linux_tracker: Option<LinuxWatchTracker>,
    callback: F,
) {
    #[cfg(not(target_os = "linux"))]
    let _ = (&watcher_slot, watch_config);
    let mut buffer = DebounceBuffer::new(debounce, whole_tree_rescan(root));
    let mut stop_requested = false;

    loop {
        if poll_stop(&stop_rx, &mut stop_requested) {
            // Provider shutdown was requested before this signal was sent. Its
            // bounded raw queue can still contain events the debounce has not
            // seen, including a coverage-loss notice. Drain that queue before
            // flushing; a stop signal must not jump ahead of accepted edits.
            if watcher_active {
                for event in rx.try_iter().take(WATCH_QUEUE_CAPACITY) {
                    let admitted = match event {
                        Ok(event) => watch_event_paths(root, event, &mut ignore_cache)
                            .filter_queue(|queue| fallback.filter_admitted(root, queue)),
                        Err(error) => WatchPaths::queued(watch_error_paths(root, &error)),
                    };
                    buffer.absorb(admitted, Instant::now());
                }
            }
            if overflowed.swap(false, Ordering::Relaxed) {
                buffer.push(whole_tree_rescan(root), Instant::now());
            }
            // Hand over what is buffered before the thread goes away.
            if let Some(paths) =
                release_batch(root, buffer.flush(), &mut ignore_cache, &mut buffer, true)
            {
                callback(paths);
            }

            if watcher_active {
                // The callback owns the sole raw-event sender. Disconnection,
                // unlike the watcher's destructor returning, proves that no late
                // backend callback can arrive. Flush already observed work first
                // so waiting for a slow backend does not delay its durable record.
                let deadline = Instant::now() + WATCH_SHUTDOWN_GRACE;
                let quiesced = loop {
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        break false;
                    };
                    match rx.recv_timeout(remaining) {
                        Ok(event) => {
                            let admitted = match event {
                                Ok(event) => watch_event_paths(root, event, &mut ignore_cache)
                                    .filter_queue(|queue| fallback.filter_admitted(root, queue)),
                                Err(error) => WatchPaths::queued(watch_error_paths(root, &error)),
                            };
                            buffer.absorb(admitted, Instant::now());
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break true,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break false,
                    }
                };
                if !quiesced {
                    warn!(
                        "watcher callbacks did not stop within {WATCH_SHUTDOWN_GRACE:?}; \
                         queueing a whole-tree rescan because final event coverage is unknown"
                    );
                    buffer.push(whole_tree_rescan(root), Instant::now());
                }
                // A callback may have refused an event after the first drain but
                // before dropping its sender. Disconnection covers that refusal too.
                if overflowed.swap(false, Ordering::Relaxed) {
                    buffer.push(whole_tree_rescan(root), Instant::now());
                }
                if let Some(paths) =
                    release_batch(root, buffer.flush(), &mut ignore_cache, &mut buffer, true)
                {
                    callback(paths);
                }
            }
            break;
        }
        // Deliver matured batches on the event path too: a tree under
        // continuous churn never lets `recv_timeout` expire, so a flush
        // evaluated only on silence would never run again.
        if overflowed.swap(false, Ordering::Relaxed) {
            warn!(
                "watcher event queue overflowed ({WATCH_QUEUE_CAPACITY} events); \
                 requesting a whole-tree rescan of {root:?} rather than reporting \
                 the tree quiet"
            );
            buffer.push(whole_tree_rescan(root), Instant::now());
        }
        let now = Instant::now();
        if let Some(paths) = release_batch(
            root,
            buffer.take_ready(now),
            &mut ignore_cache,
            &mut buffer,
            false,
        ) {
            if crate::diag::enabled() {
                crate::diag::event("t2b_flush", &format!("{paths:?}"));
            }
            callback(paths);
        }
        backlog.buffer_changed(&buffer);

        #[cfg(target_os = "macos")]
        if watcher_active
            && !fallback.force
            && fallback.last_canary_check.elapsed() >= FSEVENTS_CANARY_TTL
        {
            fallback.last_canary_check = Instant::now();
            let now_degraded = fseventsd_is_degraded();
            if now_degraded && !fallback.enabled {
                let scan_start = Instant::now();
                let policy = ignore_cache.path_policy(root).clone();
                match MetadataSnapshot::capture(root, &policy, &stop_rx, &mut stop_requested) {
                    Some(snap) => {
                        let scan_dur = scan_start.elapsed();
                        fallback.enabled = true;
                        fallback.snapshot = Some(snap);
                        fallback.next_scan_at =
                            Instant::now() + adaptive_fallback_interval(scan_dur);
                        health.set_poll(
                            health.snapshot().max_watch_dirs,
                            "fseventsd canary timed out; using metadata polling",
                        );
                        // Cover any edits the OS watcher may have dropped while
                        // degrading between startup and this canary timeout.
                        buffer.push(whole_tree_rescan(root), Instant::now());
                        backlog.buffer_changed(&buffer);
                        info!(
                            "fseventsd canary timed out; engaged metadata fallback watcher for {root:?}"
                        );
                        if crate::diag::enabled() {
                            crate::diag::event(
                                "fallback_state",
                                "engaged=true reason=canary_timeout",
                            );
                        }
                    }
                    None => continue,
                }
            } else if !now_degraded && fallback.enabled {
                fallback.enabled = false;
                fallback.snapshot = None;
                let prev = health.snapshot();
                health.set_native(prev.watched_dirs.max(1), prev.max_watch_dirs);
                info!(
                    "fseventsd canary recovered; disengaged metadata fallback watcher for {root:?}"
                );
                if crate::diag::enabled() {
                    crate::diag::event("fallback_state", "engaged=false reason=canary_recovered");
                }
            }
        }

        if fallback.enabled && Instant::now() >= fallback.next_scan_at {
            let scan_start = Instant::now();
            let policy = ignore_cache.path_policy(root).clone();
            let Some(next_snapshot) =
                MetadataSnapshot::capture(root, &policy, &stop_rx, &mut stop_requested)
            else {
                continue;
            };
            let scan_dur = scan_start.elapsed();
            if let Some(prev) = fallback.snapshot.as_ref() {
                let synthetic = diff_snapshot_events(prev, &next_snapshot);
                if !synthetic.is_empty() {
                    for event in synthetic {
                        let diag_desc = if crate::diag::enabled() {
                            format!("{:?}/{:?}", event.kind, event.paths)
                        } else {
                            String::new()
                        };
                        if crate::diag::enabled() {
                            crate::diag::event("t1_fallback", &diag_desc);
                        }
                        let admitted = watch_event_paths(root, event, &mut ignore_cache)
                            .filter_queue(|queue| fallback.filter_admitted(root, queue));
                        if crate::diag::enabled() {
                            crate::diag::event(
                                "t2_filter",
                                &format!("{diag_desc} -> admitted={admitted:?}"),
                            );
                        }
                        buffer.absorb(admitted, Instant::now());
                        backlog.buffer_changed(&buffer);
                    }
                }
            }
            fallback.snapshot = Some(next_snapshot);
            fallback.next_scan_at = Instant::now() + adaptive_fallback_interval(scan_dur);
            if let Some(paths) = release_batch(
                root,
                buffer.take_ready(Instant::now()),
                &mut ignore_cache,
                &mut buffer,
                false,
            ) {
                if crate::diag::enabled() {
                    crate::diag::event("t2b_flush", &format!("{paths:?}"));
                }
                callback(paths);
            }
            backlog.buffer_changed(&buffer);
        }

        let mut wait_budget = WATCH_LOOP_POLL_SLICE;
        if fallback.enabled {
            wait_budget = wait_budget.min(
                fallback
                    .next_scan_at
                    .saturating_duration_since(Instant::now()),
            );
        }
        if buffer.holds_paths() {
            wait_budget = wait_budget.min(debounce.max(Duration::from_millis(10)));
        }

        if !watcher_active {
            match stop_rx.recv_timeout(wait_budget) {
                Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    stop_requested = true;
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(paths) = release_batch(
                        root,
                        buffer.take_ready(Instant::now()),
                        &mut ignore_cache,
                        &mut buffer,
                        false,
                    ) {
                        if crate::diag::enabled() {
                            crate::diag::event("t2b_flush", &format!("{paths:?}"));
                        }
                        callback(paths);
                    }
                    backlog.buffer_changed(&buffer);
                }
            }
            continue;
        }

        match rx.recv_timeout(wait_budget) {
            Ok(Ok(event)) => {
                let diag_desc = if crate::diag::enabled() {
                    format!("{:?}/{:?}", event.kind, event.paths)
                } else {
                    String::new()
                };
                #[cfg(target_os = "linux")]
                let dynamic_event = if linux_tracker.is_some()
                    && (matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(ModifyKind::Name(_))
                    ) || event.paths.iter().any(|p| is_ignore_rule_file(p)))
                {
                    Some((event.kind, event.paths.clone()))
                } else {
                    None
                };

                let admitted = watch_event_paths(root, event, &mut ignore_cache)
                    .filter_queue(|queue| fallback.filter_admitted(root, queue));
                if crate::diag::enabled() {
                    crate::diag::event(
                        "t2_filter",
                        &format!("{diag_desc} -> admitted={admitted:?}"),
                    );
                }
                buffer.absorb(admitted, Instant::now());
                backlog.event_consumed(&buffer);

                #[cfg(target_os = "linux")]
                if let (Some(tracker), Some((kind, paths))) =
                    (linux_tracker.as_mut(), dynamic_event)
                {
                    let update_res = {
                        let mut guard = crate::lock_recover(&watcher_slot);
                        if let Some(watcher) = guard.as_mut() {
                            tracker.handle_event(
                                root,
                                kind,
                                &paths,
                                &mut ignore_cache,
                                watcher,
                                &health,
                            )
                        } else {
                            Ok(())
                        }
                    };
                    if let Err(reason) = update_res {
                        if watch_config.mode == WatchMode::Auto {
                            warn!(
                                "{reason}; releasing native watches and switching to metadata polling for {root:?}"
                            );
                            crate::lock_recover(&watcher_slot).take();
                            watcher_active = false;
                            linux_tracker = None;
                            let scan_start = Instant::now();
                            let policy = ignore_cache.path_policy(root).clone();
                            let snap = MetadataSnapshot::capture(
                                root,
                                &policy,
                                &stop_rx,
                                &mut stop_requested,
                            );
                            let scan_dur = scan_start.elapsed();
                            fallback.enabled = true;
                            fallback.snapshot = snap;
                            fallback.next_scan_at =
                                Instant::now() + adaptive_fallback_interval(scan_dur);
                            health.set_poll(health.snapshot().max_watch_dirs, reason);
                            buffer.push(whole_tree_rescan(root), Instant::now());
                            backlog.buffer_changed(&buffer);
                        } else {
                            warn!(
                                "{reason} (strict native mode; queueing whole-tree rescan for {root:?})"
                            );
                            buffer.push(whole_tree_rescan(root), Instant::now());
                            backlog.buffer_changed(&buffer);
                        }
                    }
                }
            }
            Ok(Err(error)) => {
                #[cfg(target_os = "linux")]
                if watch_config.mode == WatchMode::Auto && is_watch_limit_error(&error) {
                    let reason = format!(
                        "OS watch limit reached during watching ({error}); using metadata polling"
                    );
                    warn!(
                        "{reason}; releasing native watches and switching to metadata polling for {root:?}"
                    );
                    crate::lock_recover(&watcher_slot).take();
                    watcher_active = false;
                    linux_tracker = None;
                    let scan_start = Instant::now();
                    let policy = ignore_cache.path_policy(root).clone();
                    let snap =
                        MetadataSnapshot::capture(root, &policy, &stop_rx, &mut stop_requested);
                    let scan_dur = scan_start.elapsed();
                    fallback.enabled = true;
                    fallback.snapshot = snap;
                    fallback.next_scan_at = Instant::now() + adaptive_fallback_interval(scan_dur);
                    health.set_poll(health.snapshot().max_watch_dirs, reason);
                }
                let admitted = WatchPaths::queued(watch_error_paths(root, &error));
                buffer.absorb(admitted, Instant::now());
                backlog.event_consumed(&buffer);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if let Some(paths) = release_batch(
                    root,
                    buffer.take_ready(Instant::now()),
                    &mut ignore_cache,
                    &mut buffer,
                    false,
                ) {
                    if crate::diag::enabled() {
                        crate::diag::event("t2b_flush", &format!("{paths:?}"));
                    }
                    callback(paths);
                }
                backlog.buffer_changed(&buffer);
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                // The producer is gone, so nothing more will arrive — but what
                // already arrived is still owed to the queue, for the reason the
                // stop path above gives.
                if overflowed.swap(false, Ordering::Relaxed) {
                    buffer.push(whole_tree_rescan(root), Instant::now());
                }
                if let Some(paths) =
                    release_batch(root, buffer.flush(), &mut ignore_cache, &mut buffer, true)
                {
                    callback(paths);
                }
                break;
            }
        }
    }
}

/// Start a debounced recursive file watcher. The returned handle keeps the
/// producer alive and requests shutdown before its consumer drains callbacks
/// through channel disconnection, or records a rescan if the provider stalls.
pub fn start_file_watcher<P: AsRef<Path>, F: Fn(Vec<String>) + Send + 'static>(
    root_path: P,
    callback: F,
) -> anyhow::Result<WatcherHandle> {
    start_file_watcher_observed(root_path, callback, WatchBacklog::default())
}

/// [`start_file_watcher`] that reports, through `backlog`, whether events are
/// still in flight between the OS and the callback.
pub fn start_file_watcher_observed<P: AsRef<Path>, F: Fn(Vec<String>) + Send + 'static>(
    root_path: P,
    callback: F,
    backlog: WatchBacklog,
) -> anyhow::Result<WatcherHandle> {
    start_file_watcher_observed_excluding(root_path, callback, backlog, |_| false)
}

/// [`start_file_watcher_observed`] that drops OS events naming only paths the
/// caller owns (for example the daemon's own IPC socket or `<db>.artifacts.json`
/// stamp and its atomic `.tmp` siblings) before they enter the debounce buffer
/// or mark `backlog` busy.
pub(crate) fn start_file_watcher_observed_excluding<
    P: AsRef<Path>,
    F: Fn(Vec<String>) + Send + 'static,
    E: Fn(&Path) -> bool + Send + 'static,
>(
    root_path: P,
    callback: F,
    backlog: WatchBacklog,
    is_excluded: E,
) -> anyhow::Result<WatcherHandle> {
    start_file_watcher_configured(
        root_path,
        callback,
        backlog,
        is_excluded,
        WatchConfig::default(),
        Arc::new(WatcherHealthState::default()),
    )
}

/// [`start_file_watcher_observed_excluding`] with explicit [`WatchConfig`] and
/// shared [`WatcherHealthState`].
pub(crate) fn start_file_watcher_configured<
    P: AsRef<Path>,
    F: Fn(Vec<String>) + Send + 'static,
    E: Fn(&Path) -> bool + Send + 'static,
>(
    root_path: P,
    callback: F,
    backlog: WatchBacklog,
    is_excluded: E,
    watch_config: WatchConfig,
    health: Arc<WatcherHealthState>,
) -> anyhow::Result<WatcherHandle> {
    start_file_watcher_inner(
        root_path,
        callback,
        backlog,
        Duration::from_secs(2),
        false,
        false,
        is_excluded,
        watch_config,
        health,
    )
}

#[cfg(test)]
fn start_file_watcher_with_test_mode<P: AsRef<Path>, F: Fn(Vec<String>) + Send + 'static>(
    root_path: P,
    callback: F,
    debounce: Duration,
    silence_os_events: bool,
    force_fallback: bool,
) -> anyhow::Result<WatcherHandle> {
    start_file_watcher_inner(
        root_path,
        callback,
        WatchBacklog::default(),
        debounce,
        silence_os_events,
        force_fallback,
        |_| false,
        WatchConfig::default(),
        Arc::new(WatcherHealthState::default()),
    )
}

const DEFAULT_LINUX_WATCH_BUDGET_CAP: usize = 65_536;
const DEFAULT_LINUX_WATCH_BUDGET_FALLBACK: usize = 16_384;

/// Compute a safe per-daemon Linux watch-descriptor budget from
/// `fs.inotify.max_user_watches` (25% of host quota, capped at 65,536).
fn compute_linux_default_watch_budget(limits: &WatchLimits) -> usize {
    match limits.max_user_watches {
        Some(0) => 0,
        Some(max_watches) => usize::try_from(max_watches / 4)
            .unwrap_or(usize::MAX)
            .clamp(1, DEFAULT_LINUX_WATCH_BUDGET_CAP),
        None => DEFAULT_LINUX_WATCH_BUDGET_FALLBACK,
    }
}

fn effective_max_watch_dirs(config: WatchConfig, limits: &WatchLimits) -> Option<usize> {
    if let Some(explicit) = config.max_watch_dirs {
        return Some(explicit);
    }
    #[cfg(target_os = "linux")]
    {
        if config.mode == WatchMode::Auto {
            Some(compute_linux_default_watch_budget(limits))
        } else {
            None
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, limits);
        None
    }
}

fn is_watch_limit_error(error: &notify::Error) -> bool {
    const EMFILE: i32 = 24;
    const ENOSPC: i32 = 28;
    match &error.kind {
        notify::ErrorKind::MaxFilesWatch => true,
        notify::ErrorKind::Io(io) => matches!(io.raw_os_error(), Some(EMFILE | ENOSPC)),
        _ => false,
    }
}

#[cfg(target_os = "linux")]
fn is_not_found_watch_error(error: &notify::Error) -> bool {
    matches!(
        &error.kind,
        notify::ErrorKind::PathNotFound
            | notify::ErrorKind::Io(_) if matches!(&error.kind, notify::ErrorKind::PathNotFound)
                || matches!(&error.kind, notify::ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
    )
}

#[cfg(target_os = "linux")]
enum LinuxWatchInitError {
    BudgetExceeded { attempted: usize, limit: usize },
    WatchError { path: PathBuf, error: notify::Error },
}

#[cfg(target_os = "linux")]
struct LinuxWatchTracker {
    watched: BTreeSet<PathBuf>,
    git_ref_roots: BTreeSet<PathBuf>,
    max_watch_dirs: Option<usize>,
}

#[cfg(target_os = "linux")]
impl LinuxWatchTracker {
    fn collect_repo_dirs(
        root: &Path,
        start: &Path,
        policy: &PathPolicy,
        limit: Option<usize>,
        out: &mut BTreeSet<PathBuf>,
    ) -> Result<(), usize> {
        let walk_root = root.to_path_buf();
        let walk_start = start.to_path_buf();
        let dir_policy = policy.clone();
        let walker = walk_builder_with_entry_filter(start, move |entry| {
            let path = entry.path();
            if path == walk_root || path == walk_start {
                return true;
            }
            if entry.file_type().is_some_and(|ft| ft.is_dir()) {
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| STATE_DIR_NAMES.contains(&name))
                {
                    return false;
                }
                if let Ok(rel) = path.strip_prefix(&walk_root) {
                    if let Ok(key) = repo_relative_key(&rel.to_string_lossy()) {
                        if dir_policy.evaluate_dir(&key).is_some() {
                            return false;
                        }
                    }
                }
                if is_cache_directory(path).unwrap_or(false) {
                    return false;
                }
            }
            true
        })
        .build();

        for result in walker {
            let Ok(entry) = result else {
                continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_dir()) {
                continue;
            }
            out.insert(entry.into_path());
            if let Some(cap) = limit {
                if out.len() > cap {
                    return Err(out.len());
                }
            }
        }
        Ok(())
    }

    fn collect_dir_tree_plain(
        start: &Path,
        limit: Option<usize>,
        out: &mut BTreeSet<PathBuf>,
    ) -> Result<(), usize> {
        if !start.is_dir() {
            return Ok(());
        }
        let mut stack = vec![start.to_path_buf()];
        while let Some(dir) = stack.pop() {
            out.insert(dir.clone());
            if let Some(cap) = limit {
                if out.len() > cap {
                    return Err(out.len());
                }
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    stack.push(entry.path());
                }
            }
        }
        Ok(())
    }

    fn collect_git_metadata_dirs(
        root: &Path,
        limit: Option<usize>,
        out: &mut BTreeSet<PathBuf>,
        ref_roots: &mut BTreeSet<PathBuf>,
    ) -> Result<(), usize> {
        match git_metadata(root) {
            Ok(Some(metadata)) => {
                // Watch only narrow Git metadata surfaces (HEAD, packed-refs,
                // refs/**, info/exclude) — never `.git/objects`.
                for shallow in [
                    metadata.git_dir.clone(),
                    metadata.common_dir.clone(),
                    metadata.common_dir.join("info"),
                ] {
                    if shallow.is_dir() {
                        out.insert(shallow);
                        if let Some(cap) = limit {
                            if out.len() > cap {
                                return Err(out.len());
                            }
                        }
                    }
                }
                for refs_dir in [
                    metadata.common_dir.join("refs"),
                    metadata.git_dir.join("refs"),
                ] {
                    if refs_dir.is_dir() {
                        ref_roots.insert(refs_dir.clone());
                        Self::collect_dir_tree_plain(&refs_dir, limit, out)?;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                warn!(
                    "cannot resolve Git metadata for {root:?}: {error}; watching {root:?} without gitdir watches"
                );
            }
        }
        Ok(())
    }

    fn collect_all_desired(
        root: &Path,
        policy: &PathPolicy,
        limit: Option<usize>,
    ) -> Result<(BTreeSet<PathBuf>, BTreeSet<PathBuf>), usize> {
        let mut desired = BTreeSet::new();
        let mut ref_roots = BTreeSet::new();
        Self::collect_repo_dirs(root, root, policy, limit, &mut desired)?;
        Self::collect_git_metadata_dirs(root, limit, &mut desired, &mut ref_roots)?;
        Ok((desired, ref_roots))
    }

    fn register_initial(
        root: &Path,
        policy: &PathPolicy,
        max_watch_dirs: Option<usize>,
        watcher: &mut RecommendedWatcher,
    ) -> Result<Self, LinuxWatchInitError> {
        let (desired, git_ref_roots) = Self::collect_all_desired(root, policy, max_watch_dirs)
            .map_err(|attempted| LinuxWatchInitError::BudgetExceeded {
                attempted,
                limit: max_watch_dirs.unwrap_or(0),
            })?;
        let mut watched = BTreeSet::new();
        for dir in desired {
            match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    watched.insert(dir);
                }
                Err(error) if is_not_found_watch_error(&error) => continue,
                Err(error) => {
                    return Err(LinuxWatchInitError::WatchError { path: dir, error });
                }
            }
        }
        Ok(Self {
            watched,
            git_ref_roots,
            max_watch_dirs,
        })
    }

    fn dir_is_watchable_under_root(
        root: &Path,
        dir: &Path,
        ignore_cache: &mut IgnoreVerdictCache,
    ) -> bool {
        let Ok(rel) = dir.strip_prefix(root) else {
            return false;
        };
        if rel.as_os_str().is_empty() {
            return true;
        }
        for component in rel.components() {
            if let std::path::Component::Normal(name) = component {
                if name
                    .to_str()
                    .is_some_and(|s| STATE_DIR_NAMES.contains(&s) || s == ".git" || s == ".jj")
                {
                    return false;
                }
            }
        }
        if let Ok(key) = repo_relative_key(&rel.to_string_lossy()) {
            if ignore_cache.path_policy(root).evaluate_dir(&key).is_some() {
                return false;
            }
        }
        if is_cache_directory(dir).unwrap_or(false) {
            return false;
        }
        if matches!(
            ignore_cache.check_with(root, dir, true, SiblingChurn::Tolerated),
            Ok(Some(true))
        ) {
            return false;
        }
        true
    }

    fn watch_new_dirs(
        &mut self,
        candidates: BTreeSet<PathBuf>,
        watcher: &mut RecommendedWatcher,
    ) -> Result<(), String> {
        for dir in candidates {
            if self.watched.contains(&dir) {
                continue;
            }
            if let Some(limit) = self.max_watch_dirs {
                if self.watched.len() + 1 > limit {
                    return Err(format!(
                        "watch directory budget exceeded ({} > {limit}); using metadata polling",
                        self.watched.len() + 1
                    ));
                }
            }
            match watcher.watch(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched.insert(dir);
                }
                Err(error) if is_not_found_watch_error(&error) => continue,
                Err(error) if is_watch_limit_error(&error) => {
                    return Err(format!(
                        "OS watch limit reached while watching {}: {error}; using metadata polling",
                        dir.display()
                    ));
                }
                Err(error) => {
                    warn!("failed to watch new directory {}: {error}", dir.display());
                }
            }
        }
        Ok(())
    }

    fn handle_event(
        &mut self,
        root: &Path,
        kind: EventKind,
        paths: &[PathBuf],
        ignore_cache: &mut IgnoreVerdictCache,
        watcher: &mut RecommendedWatcher,
        health: &WatcherHealthState,
    ) -> Result<(), String> {
        let mut changed = false;

        if matches!(
            kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        ) {
            for path in paths {
                if !path.exists() {
                    let removed: Vec<PathBuf> = self
                        .watched
                        .iter()
                        .filter(|p| *p == path || p.starts_with(path))
                        .cloned()
                        .collect();
                    for dead in removed {
                        let _ = watcher.unwatch(&dead);
                        self.watched.remove(&dead);
                        changed = true;
                    }
                }
            }
        }

        if matches!(
            kind,
            EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_))
        ) {
            for path in paths {
                if !std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir()) {
                    continue;
                }
                let under_git_refs = self.git_ref_roots.iter().any(|r| path.starts_with(r));
                let mut candidates = BTreeSet::new();
                if under_git_refs {
                    let remaining = self
                        .max_watch_dirs
                        .map(|cap| cap.saturating_sub(self.watched.len()));
                    if let Err(over) =
                        Self::collect_dir_tree_plain(path, remaining, &mut candidates)
                    {
                        return Err(format!(
                            "watch directory budget exceeded ({} > {}); using metadata polling",
                            self.watched.len() + over,
                            self.max_watch_dirs.unwrap_or(0)
                        ));
                    }
                } else if path.starts_with(root)
                    && Self::dir_is_watchable_under_root(root, path, ignore_cache)
                {
                    let policy = ignore_cache.path_policy(root).clone();
                    let remaining = self
                        .max_watch_dirs
                        .map(|cap| cap.saturating_sub(self.watched.len()));
                    if let Err(over) =
                        Self::collect_repo_dirs(root, path, &policy, remaining, &mut candidates)
                    {
                        return Err(format!(
                            "watch directory budget exceeded ({} > {}); using metadata polling",
                            self.watched.len() + over,
                            self.max_watch_dirs.unwrap_or(0)
                        ));
                    }
                }
                if !candidates.is_empty() {
                    self.watch_new_dirs(candidates, watcher)?;
                    changed = true;
                }
            }
        }

        if paths.iter().any(|p| is_ignore_rule_file(p)) {
            let policy = ignore_cache.path_policy(root).clone();
            match Self::collect_all_desired(root, &policy, self.max_watch_dirs) {
                Ok((desired, ref_roots)) => {
                    self.git_ref_roots = ref_roots;
                    let stale: Vec<PathBuf> = self.watched.difference(&desired).cloned().collect();
                    for dir in stale {
                        let _ = watcher.unwatch(&dir);
                        self.watched.remove(&dir);
                        changed = true;
                    }
                    let additions: BTreeSet<PathBuf> =
                        desired.difference(&self.watched).cloned().collect();
                    if !additions.is_empty() {
                        self.watch_new_dirs(additions, watcher)?;
                        changed = true;
                    }
                }
                Err(attempted) => {
                    return Err(format!(
                        "watch directory budget exceeded after ignore-rule update ({attempted} > {}); using metadata polling",
                        self.max_watch_dirs.unwrap_or(0)
                    ));
                }
            }
        }

        if changed {
            health.set_watched_dirs(self.watched.len());
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn start_file_watcher_inner<
    P: AsRef<Path>,
    F: Fn(Vec<String>) + Send + 'static,
    E: Fn(&Path) -> bool + Send + 'static,
>(
    root_path: P,
    callback: F,
    backlog: WatchBacklog,
    debounce: Duration,
    silence_os_events: bool,
    force_fallback: bool,
    is_excluded: E,
    watch_config: WatchConfig,
    health: Arc<WatcherHealthState>,
) -> anyhow::Result<WatcherHandle> {
    let root = root_path.as_ref().canonicalize()?;
    let limits = read_watch_limits();
    let max_watch_dirs = effective_max_watch_dirs(watch_config, &limits);
    let (tx, rx) = sync_channel(WATCH_QUEUE_CAPACITY);
    let (stop_tx, stop_rx) = channel();
    // Set when the queue refuses an event. Read and cleared by the loop, which
    // answers it with a rescan.
    let overflowed = Arc::new(AtomicBool::new(false));

    // Poll mode skips `RecommendedWatcher::new` completely and starts directly
    // in `FallbackState` metadata polling.
    if watch_config.mode == WatchMode::Poll {
        let reason = "polling mode configured (watch_mode=poll)".to_string();
        health.set_poll(max_watch_dirs, reason);
        let fallback = FallbackState::initial(&root, true, None);
        let watcher_slot = Arc::new(Mutex::new(None));
        let loop_watcher = Arc::clone(&watcher_slot);
        let loop_health = Arc::clone(&health);
        let loop_backlog = backlog.clone();
        let thread = std::thread::spawn(move || {
            run_watch_loop_with_fallback(
                &root,
                rx,
                stop_rx,
                &overflowed,
                &loop_backlog,
                debounce,
                fallback,
                IgnoreVerdictCache::default(),
                loop_watcher,
                false,
                watch_config,
                loop_health,
                #[cfg(target_os = "linux")]
                None,
                callback,
            );
        });
        return Ok(WatcherHandle {
            watcher: watcher_slot,
            stop: Some(stop_tx),
            thread: Some(thread),
            health,
        });
    }

    let overflow_writer = Arc::clone(&overflowed);
    let offer_backlog = backlog.clone();
    let watcher_result = RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| {
            if silence_os_events {
                return;
            }
            let event = match event {
                Ok(mut ev) => {
                    let had_paths = !ev.paths.is_empty();
                    ev.paths.retain(|path| !is_excluded(path));
                    if had_paths && ev.paths.is_empty() {
                        return;
                    }
                    Ok(ev)
                }
                Err(err) => Err(err),
            };
            offer_watch_event(&tx, &overflow_writer, &offer_backlog, event);
        },
        Config::default(),
    );

    let mut watcher_opt: Option<RecommendedWatcher> = match watcher_result {
        Ok(w) => Some(w),
        Err(error) => {
            if watch_config.mode == WatchMode::Auto && is_watch_limit_error(&error) {
                let explained = explain_watch_error(error, "start a file watcher", &root, &limits);
                warn!("{explained}; falling back to read-only metadata polling");
                health.set_poll(
                    max_watch_dirs,
                    format!("OS watch limit reached at startup ({explained})"),
                );
                None
            } else {
                return Err(explain_watch_error(
                    error,
                    "start a file watcher",
                    &root,
                    &limits,
                ));
            }
        }
    };

    #[cfg(target_os = "linux")]
    let mut linux_tracker: Option<LinuxWatchTracker> = None;

    if let Some(ref mut watcher) = watcher_opt {
        #[cfg(target_os = "linux")]
        {
            let policy = PathPolicy::for_root(&root);
            match LinuxWatchTracker::register_initial(&root, &policy, max_watch_dirs, watcher) {
                Ok(tracker) => {
                    health.set_native(tracker.watched.len(), max_watch_dirs);
                    linux_tracker = Some(tracker);
                }
                Err(LinuxWatchInitError::BudgetExceeded { attempted, limit }) => {
                    let reason = format!(
                        "watch directory budget exceeded ({attempted} > {limit}); using metadata polling"
                    );
                    if watch_config.mode == WatchMode::Auto {
                        warn!("{reason} for {root:?}");
                        watcher_opt = None;
                        health.set_poll(max_watch_dirs, reason);
                    } else {
                        return Err(anyhow::anyhow!(
                            "watch directory budget exceeded for {} ({attempted} > {limit}) in strict native watch mode",
                            root.display()
                        ));
                    }
                }
                Err(LinuxWatchInitError::WatchError { path, error }) => {
                    if watch_config.mode == WatchMode::Auto && is_watch_limit_error(&error) {
                        let explained = explain_watch_error(error, "watch", &path, &limits);
                        warn!("{explained}; falling back to read-only metadata polling");
                        watcher_opt = None;
                        health.set_poll(
                            max_watch_dirs,
                            format!("OS watch limit reached ({explained})"),
                        );
                    } else {
                        return Err(explain_watch_error(error, "watch", &path, &limits));
                    }
                }
            }
        }

        #[cfg(not(target_os = "linux"))]
        {
            let mut watched_count = 0usize;
            let mut fell_back = false;
            if let Err(error) = watcher.watch(&root, RecursiveMode::Recursive) {
                if watch_config.mode == WatchMode::Auto && is_watch_limit_error(&error) {
                    let explained = explain_watch_error(error, "watch", &root, &limits);
                    warn!("{explained}; falling back to read-only metadata polling");
                    fell_back = true;
                    health.set_poll(
                        max_watch_dirs,
                        format!("OS watch limit reached ({explained})"),
                    );
                } else {
                    return Err(explain_watch_error(error, "watch", &root, &limits));
                }
            } else {
                watched_count += 1;
            }
            if !fell_back {
                match git_metadata(&root) {
                    Ok(Some(metadata)) => {
                        // Linked worktrees keep HEAD and shared refs/excludes outside the source
                        // root. Watch only metadata surfaces, never shared object storage.
                        let mut watched = BTreeSet::new();
                        for (path, recursive) in [
                            (metadata.git_dir, false),
                            (metadata.common_dir.clone(), false),
                            (metadata.common_dir.join("refs"), true),
                            (metadata.common_dir.join("info"), true),
                        ] {
                            if !path.starts_with(&root)
                                && path.exists()
                                && watched.insert(path.clone())
                            {
                                if let Err(error) = watcher.watch(
                                    &path,
                                    if recursive {
                                        RecursiveMode::Recursive
                                    } else {
                                        RecursiveMode::NonRecursive
                                    },
                                ) {
                                    if watch_config.mode == WatchMode::Auto
                                        && is_watch_limit_error(&error)
                                    {
                                        let explained =
                                            explain_watch_error(error, "watch", &path, &limits);
                                        warn!(
                                            "{explained}; falling back to read-only metadata polling"
                                        );
                                        fell_back = true;
                                        health.set_poll(
                                            max_watch_dirs,
                                            format!("OS watch limit reached ({explained})"),
                                        );
                                        break;
                                    }
                                    return Err(explain_watch_error(
                                        error, "watch", &path, &limits,
                                    ));
                                }
                                watched_count += 1;
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(
                            "cannot resolve Git metadata for {root:?}: {error}; watching {root:?} without external gitdir watches"
                        );
                    }
                }
            }
            if fell_back {
                watcher_opt = None;
            } else {
                health.set_native(watched_count, max_watch_dirs);
            }
        }
    }

    let watcher_active = watcher_opt.is_some();
    // Capture the baseline metadata snapshot before returning when fallback is
    // engaged so edits arriving immediately after start_file_watcher returns are
    // strictly newer than the baseline.
    let fallback = FallbackState::initial(&root, force_fallback || !watcher_active, None);
    if fallback.enabled && watcher_active {
        health.set_poll(
            max_watch_dirs,
            "metadata polling fallback engaged at startup",
        );
    }

    let watcher_slot = Arc::new(Mutex::new(watcher_opt));
    let loop_watcher = Arc::clone(&watcher_slot);
    let loop_health = Arc::clone(&health);
    let loop_backlog = backlog.clone();
    let thread = std::thread::spawn(move || {
        run_watch_loop_with_fallback(
            &root,
            rx,
            stop_rx,
            &overflowed,
            &loop_backlog,
            debounce,
            fallback,
            IgnoreVerdictCache::default(),
            loop_watcher,
            watcher_active,
            watch_config,
            loop_health,
            #[cfg(target_os = "linux")]
            linux_tracker,
            callback,
        );
    });

    Ok(WatcherHandle {
        watcher: watcher_slot,
        stop: Some(stop_tx),
        thread: Some(thread),
        health,
    })
}

/// The kernel limits a file watcher runs into, read when one is refused.
///
/// Each is `None` where it cannot be read (any host other than Linux, or a
/// sandbox without `/proc`). A missing value is printed as unknown, never as a
/// number, so the error does not claim a limit nobody read.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct WatchLimits {
    /// `fs.inotify.max_user_instances`: inotify instances per user. Every
    /// running daemon's watcher holds one.
    max_user_instances: Option<u64>,
    /// `fs.inotify.max_user_watches`: watched directories per user, summed
    /// over every daemon of that user.
    max_user_watches: Option<u64>,
    /// This process's soft open-file limit (`ulimit -n`).
    open_files_soft: Option<u64>,
}

fn read_watch_limits() -> WatchLimits {
    let number = |path: &str| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
    };
    WatchLimits {
        max_user_instances: number("/proc/sys/fs/inotify/max_user_instances"),
        max_user_watches: number("/proc/sys/fs/inotify/max_user_watches"),
        open_files_soft: std::fs::read_to_string("/proc/self/limits")
            .ok()
            .and_then(|limits| soft_open_files(&limits)),
    }
}

/// The soft limit from the `Max open files` row of `/proc/self/limits`.
fn soft_open_files(limits: &str) -> Option<u64> {
    limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|soft| soft.parse().ok())
}

/// The error for a watcher the OS refused, naming the limit that most likely
/// refused it and the current values of every limit involved.
///
/// notify reports an exhausted watch count (`ENOSPC` on adding a watch) as
/// `MaxFilesWatch`; it reports an exhausted inotify instance count as the raw
/// `EMFILE` from `inotify_init`, the same errno as running out of file
/// descriptors. So an `EMFILE` names both causes. Before this, a daemon that hit
/// either limit exited with only "Too many open files (os error 24)" or "OS
/// file watch limit reached.", and 128 daemons on a stock Ubuntu runner died
/// at startup with nothing in their logs naming a sysctl.
fn explain_watch_error(
    error: notify::Error,
    action: &str,
    path: &Path,
    limits: &WatchLimits,
) -> anyhow::Error {
    const EMFILE: i32 = 24;
    let cause = match &error.kind {
        notify::ErrorKind::MaxFilesWatch => Some(
            "the per-user inotify watch limit (fs.inotify.max_user_watches) is used up; \
             every daemon of this user counts against it",
        ),
        notify::ErrorKind::Io(io) if io.raw_os_error() == Some(EMFILE) => Some(
            "the per-user inotify instance limit (fs.inotify.max_user_instances, one per \
             running devmap daemon) or this process's open-file limit is used up",
        ),
        _ => None,
    };
    let Some(cause) = cause else {
        return anyhow::anyhow!("could not {action} {}: {error}", path.display());
    };
    let shown = |value: Option<u64>| value.map_or_else(|| "unknown".to_string(), |v| v.to_string());
    anyhow::anyhow!(
        "could not {action} {}: {error}. Likely cause: {cause}. Current limits: \
         fs.inotify.max_user_instances={}, fs.inotify.max_user_watches={}, open files \
         (soft)={}. On Linux, raise the inotify limits with \
         `sudo sysctl -w fs.inotify.max_user_instances=1024` (or max_user_watches), and \
         persist them in /etc/sysctl.d/",
        path.display(),
        shown(limits.max_user_instances),
        shown(limits.max_user_watches),
        shown(limits.open_files_soft),
    )
}

#[cfg(test)]
mod watch_limit_error_tests {
    use super::*;

    fn limits() -> WatchLimits {
        WatchLimits {
            max_user_instances: Some(128),
            max_user_watches: Some(65_536),
            open_files_soft: None,
        }
    }

    #[test]
    fn an_exhausted_instance_count_names_both_causes_and_the_live_limits() {
        let error = notify::Error::io(std::io::Error::from_raw_os_error(24));
        let text = explain_watch_error(error, "start a file watcher", Path::new("/r"), &limits())
            .to_string();
        assert!(
            text.starts_with("could not start a file watcher /r: "),
            "{text}"
        );
        assert!(
            text.contains("fs.inotify.max_user_instances, one per"),
            "{text}"
        );
        assert!(text.contains("open-file limit"), "{text}");
        assert!(text.contains("fs.inotify.max_user_instances=128"), "{text}");
        assert!(text.contains("fs.inotify.max_user_watches=65536"), "{text}");
        // A limit nobody read is said to be unknown, not given a number.
        assert!(text.contains("open files (soft)=unknown"), "{text}");
    }

    #[test]
    fn an_exhausted_watch_count_names_the_watch_limit() {
        let error = notify::Error::new(notify::ErrorKind::MaxFilesWatch);
        let text = explain_watch_error(error, "watch", Path::new("/r"), &limits()).to_string();
        assert!(
            text.contains("watch limit (fs.inotify.max_user_watches) is used up"),
            "{text}"
        );
        assert!(!text.contains("instance limit"), "{text}");
    }

    #[test]
    fn any_other_refusal_is_reported_as_it_was() {
        let error = notify::Error::io(std::io::Error::from_raw_os_error(2));
        let text = explain_watch_error(error, "watch", Path::new("/r"), &limits()).to_string();
        assert!(text.starts_with("could not watch /r: "), "{text}");
        assert!(
            !text.contains("sysctl"),
            "only a limit refusal names a limit: {text}"
        );
    }

    #[test]
    fn the_soft_open_file_limit_is_read_from_proc_self_limits() {
        let limits = "Limit                     Soft Limit           Hard Limit           Units     \n\
                      Max cpu time              unlimited            unlimited            seconds   \n\
                      Max open files            1024                 524288               files     \n";
        assert_eq!(soft_open_files(limits), Some(1024));
        assert_eq!(
            soft_open_files("Max open files            unlimited  unlimited  files\n"),
            None
        );
        assert_eq!(soft_open_files(""), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn scratch_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "devmap-watcher-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        // A git repository, because `.gitignore` is git's: the cold walk
        // applies it only inside one (`require_git`), and a fixture outside
        // one asserts a watcher verdict the walk does not share.
        std::fs::create_dir_all(root.join(".git")).unwrap();
        root.canonicalize().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn audit_an_unreadable_source_is_queued_for_retry() {
        let root = scratch_root("source-stat-error");
        let path = root.join("broken.py");
        std::os::unix::fs::symlink("broken.py", &path).unwrap();
        let error = std::fs::metadata(&path).unwrap_err();
        assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
        let mut cache = IgnoreVerdictCache::default();
        assert_eq!(
            admitted_watch_path(&root, &path, &mut cache, Attempt::MayHold),
            Admission::Queue(path.to_str().unwrap().to_string()),
            "failure to stat a changed source must survive as pending work"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn audit_shutdown_preserves_unread_events_and_overflow() {
        for overflowed in [false, true] {
            let root = scratch_root("stop-unread-events");
            let path = root.join("late.py");
            std::fs::write(&path, "def late(): pass\n").unwrap();
            let (tx, rx) = mpsc::sync_channel(1);
            tx.send(Ok(notify::Event::new(EventKind::Create(
                notify::event::CreateKind::File,
            ))
            .add_path(path.clone())))
                .unwrap();
            drop(tx);
            let (stop_tx, stop_rx) = mpsc::channel();
            stop_tx.send(()).unwrap();
            let (delivered_tx, delivered_rx) = mpsc::channel();
            run_watch_loop(
                &root,
                rx,
                stop_rx,
                &AtomicBool::new(overflowed),
                &WatchBacklog::default(),
                Duration::from_secs(2),
                |paths| delivered_tx.send(paths).unwrap(),
            );
            drop(delivered_tx);
            let delivered: Vec<_> = delivered_rx.into_iter().flatten().collect();
            let root_text = root.to_str().unwrap().to_string();
            let path_text = path.to_str().unwrap().to_string();
            assert!(
                delivered.contains(&root_text) || (!overflowed && delivered.contains(&path_text)),
                "shutdown lost an observed change: overflow={overflowed}, delivered={delivered:?}"
            );
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn audit_shutdown_waits_for_callbacks_after_the_initial_flush() {
        for (late_kind, stop_requested) in [
            ("source", true),
            ("error", true),
            ("overflow", true),
            ("overflow", false),
        ] {
            let root = scratch_root("late-shutdown-callback");
            std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
            for name in ["early.py", "late.py", "ignored.py"] {
                std::fs::write(root.join(name), "def f(): pass\n").unwrap();
            }
            let event = |name: &str| {
                Ok(
                    notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
                        .add_path(root.join(name)),
                )
            };
            let (tx, rx) = mpsc::sync_channel(4);
            tx.send(event("early.py")).unwrap();
            let (stop_tx, stop_rx) = mpsc::channel();
            if stop_requested {
                stop_tx.send(()).unwrap();
            }
            let (flushed_tx, flushed_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let (batches_tx, batches_rx) = mpsc::channel();
            let loop_root = root.clone();
            let overflowed = Arc::new(AtomicBool::new(false));
            let loop_overflowed = overflowed.clone();
            let consumer = std::thread::spawn(move || {
                let first = AtomicBool::new(true);
                run_watch_loop(
                    &loop_root,
                    rx,
                    stop_rx,
                    &loop_overflowed,
                    &WatchBacklog::default(),
                    if stop_requested {
                        Duration::from_secs(30)
                    } else {
                        Duration::ZERO
                    },
                    |paths| {
                        batches_tx.send(paths).unwrap();
                        if first.swap(false, Ordering::Relaxed) {
                            flushed_tx.send(()).unwrap();
                            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                    },
                );
            });
            // This latch proves the initial queue was drained before the late
            // producer acts; it does not depend on scheduling a sleep correctly.
            flushed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if late_kind != "overflow" {
                tx.send(event("ignored.py")).unwrap();
            }
            match late_kind {
                "source" => tx.send(event("late.py")).unwrap(),
                "error" => tx
                    .send(Err(notify::Error::generic("late backend error")))
                    .unwrap(),
                _ => overflowed.store(true, Ordering::Relaxed),
            }
            // Dropping the last callback sender acknowledges provider exit.
            drop(tx);
            release_tx.send(()).unwrap();
            consumer.join().unwrap();
            let delivered: Vec<_> = batches_rx.into_iter().flatten().collect();
            let expected = if late_kind == "source" {
                root.join("late.py")
            } else {
                root.clone()
            };
            assert!(
                delivered.contains(&expected.to_string_lossy().into_owned()),
                "late {late_kind} callback was dropped after the first flush \
                 (stop_requested={stop_requested}): {delivered:?}"
            );
            assert!(!delivered.contains(&root.join("ignored.py").to_string_lossy().into_owned()));
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn audit_a_provider_that_never_quiesces_leaves_a_durable_rescan() {
        let root = scratch_root("shutdown-quiescence-timeout");
        let database = root.join("pending.sqlite");
        let store = Arc::new(devmap_store::Store::open(&database).unwrap());
        let writer = store.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let (stop_tx, stop_rx) = mpsc::channel();
        stop_tx.send(()).unwrap();
        let (batches_tx, batches_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let loop_root = root.clone();
        let consumer = std::thread::spawn(move || {
            run_watch_loop(
                &loop_root,
                rx,
                stop_rx,
                &AtomicBool::new(false),
                &WatchBacklog::default(),
                Duration::from_secs(30),
                |paths| {
                    writer.enqueue_pending_paths(&paths).unwrap();
                    batches_tx.send(paths).unwrap();
                },
            );
            finished_tx.send(()).unwrap();
        });
        // Keep the provider's sender alive beyond the entire shutdown. A
        // bounded exit must acknowledge that the final callback is unknowable.
        finished_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("an unresponsive provider must not hang watcher shutdown");
        consumer.join().unwrap();
        assert_eq!(
            batches_rx.into_iter().flatten().collect::<Vec<_>>(),
            whole_tree_rescan(&root),
            "unconfirmed provider shutdown must leave work for the next daemon"
        );
        drop(store);
        let reopened = devmap_store::Store::open(&database).unwrap();
        assert_eq!(
            reopened.get_pending_paths().unwrap(),
            whole_tree_rescan(&root)
        );
        drop(reopened);
        drop(tx);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn audit_continuous_late_callbacks_do_not_extend_the_shutdown_deadline() {
        let root = scratch_root("shutdown-continuous-provider");
        std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
        std::fs::write(root.join("ignored.py"), "def f(): pass\n").unwrap();
        let (tx, rx) = mpsc::sync_channel(16);
        let (stop_tx, stop_rx) = mpsc::channel();
        stop_tx.send(()).unwrap();
        let (batches_tx, batches_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let producer_path = root.join("ignored.py");
        let producer = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(6);
            while Instant::now() < deadline {
                let event = Ok(notify::Event::new(EventKind::Modify(
                    notify::event::ModifyKind::Any,
                ))
                .add_path(producer_path.clone()));
                if matches!(tx.try_send(event), Err(mpsc::TrySendError::Disconnected(_))) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        });
        let loop_root = root.clone();
        let consumer = std::thread::spawn(move || {
            run_watch_loop(
                &loop_root,
                rx,
                stop_rx,
                &AtomicBool::new(false),
                &WatchBacklog::default(),
                Duration::from_secs(30),
                |paths| batches_tx.send(paths).unwrap(),
            );
            finished_tx.send(()).unwrap();
        });
        finished_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("continuous late events cannot restart the absolute shutdown deadline");
        consumer.join().unwrap();
        producer.join().unwrap();
        assert_eq!(
            batches_rx.into_iter().flatten().collect::<Vec<_>>(),
            whole_tree_rescan(&root),
            "an active provider must leave a rescan, while ignored paths stay excluded"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn linked_worktree_ignore_rules_and_external_head_are_observed() {
        let scratch = scratch_root("linked-metadata");
        let root = scratch.join("worktree");
        let common = scratch.join("shared.git");
        let git_dir = common.join("worktrees/session");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(common.join("info")).unwrap();
        std::fs::write(
            root.join(".git"),
            format!("gitdir: {}\n", git_dir.display()),
        )
        .unwrap();
        std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        std::fs::write(common.join("info/exclude"), "ignored.py\n").unwrap();
        std::fs::write(root.join("ignored.py"), "pass\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();
        assert_eq!(
            cache.check(&root, &root.join("ignored.py"), false).unwrap(),
            Some(true)
        );
        assert!(is_git_ref_event(&root, &git_dir.join("HEAD")).unwrap());
        assert!(is_git_ref_event(&root, &common.join("refs/heads/main")).unwrap());
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn changing_ignore_rules_requests_a_rescan_without_a_source_edit() {
        let root = scratch_root("ignore-rescan");
        let event = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join(".gitignore"));
        assert_eq!(
            watch_event_paths(&root, event, &mut IgnoreVerdictCache::default()),
            whole_tree_rescan(&root)
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// K-A3: the OS saying "I dropped events, rescan" is the one notice the
    /// watcher must never filter.
    ///
    /// Both backends deliver it as `EventKind::Other` carrying `Flag::Rescan`
    /// (verified in the vendored crate: `notify-6.1.1/src/fsevent.rs:114-123`
    /// for FSEvents `MUST_SCAN_SUBDIRS`, `src/inotify.rs:208-209` for
    /// `Q_OVERFLOW`), and it carries no paths. Dropping it leaves the queue
    /// empty, so `pending_count` stays 0 and `status` answers `is_fresh: true`
    /// about a generation missing an arbitrary, unknowable subset of the edits.
    ///
    /// The repository root is the store's own spelling for "a whole-tree
    /// rescan the drain expands" (`classify_pending_entry`), so that is what a
    /// lost-coverage notice must enqueue.
    #[test]
    fn a_dropped_event_notice_requests_a_whole_tree_rescan() {
        let root = scratch_root("rescan");
        let mut cache = IgnoreVerdictCache::default();

        let dropped = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        assert!(
            dropped.need_rescan(),
            "the fixture must be the notice the OS actually sends"
        );

        assert_eq!(
            watch_event_paths(&root, dropped, &mut cache),
            vec![root.to_string_lossy().into_owned()],
            "a dropped-event notice must enqueue the repository root; \
             discarding it freezes the index while `status` keeps saying fresh"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Positive control for the rescan handling: an ordinary event is still
    /// classified exactly as before, and an uninteresting one still yields
    /// nothing. A watcher that answers "rescan the world" to every event is a
    /// different bug with the same green test.
    #[test]
    fn ordinary_events_are_unaffected_by_the_rescan_handling() {
        let root = scratch_root("rescan-control");
        std::fs::write(root.join("main.py"), "def main(): pass\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();

        let modified = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("main.py"));
        assert_eq!(
            watch_event_paths(&root, modified, &mut cache),
            vec![root.join("main.py").to_string_lossy().into_owned()],
            "an ordinary edit must still be admitted as itself"
        );

        // `EventKind::Other` *without* the rescan flag carries no claim about
        // lost coverage, and `Access` never did.
        for uninteresting in [
            notify::Event::new(EventKind::Other).add_path(root.join("main.py")),
            notify::Event::new(EventKind::Access(notify::event::AccessKind::Read))
                .add_path(root.join("main.py")),
        ] {
            assert!(
                watch_event_paths(&root, uninteresting, &mut cache).is_empty(),
                "only a rescan notice may ask for a whole-tree rescan"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    /// K-A3, second half: a watch *error* is also lost coverage.
    ///
    /// `notify::ErrorKind::MaxFilesWatch` ("OS file watch limit reached") means
    /// whole subtrees are no longer watched. Logging it and continuing leaves
    /// the daemon reporting fresh about a tree it has stopped seeing.
    #[test]
    fn a_watch_error_requests_a_whole_tree_rescan() {
        let root = scratch_root("watch-error");
        let error = notify::Error::new(notify::ErrorKind::MaxFilesWatch);

        assert_eq!(
            watch_error_paths(&root, &error),
            vec![root.to_string_lossy().into_owned()],
            "a watcher that lost its watches must ask for a rescan, not just log"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// K-A1 at the watcher: one malformed glob in `.gitignore` must not make
    /// the watcher drop every path in the tree.
    ///
    /// `[z-a]` is a plausible typo that `git` tolerates and `ignore` rejects.
    /// `GitignoreBuilder::add` reports it as a *partial* error with every other
    /// line still compiled, but `add_ignore_rules` treated any return as fatal,
    /// so the verdict for every path became `Err` — which this loop read as
    /// "not a path to index", the same answer a genuinely ignored path gets.
    #[test]
    fn a_malformed_ignore_glob_does_not_make_the_watcher_drop_the_tree() {
        let root = scratch_root("malformed-glob");
        std::fs::write(root.join(".gitignore"), "ignored.py\n[z-a]\n").unwrap();
        std::fs::write(root.join("main.py"), "def main(): pass\n").unwrap();
        std::fs::write(root.join("ignored.py"), "def ignored(): pass\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();

        let edited = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("main.py"));
        assert_eq!(
            watch_event_paths(&root, edited, &mut cache),
            vec![root.join("main.py").to_string_lossy().into_owned()],
            "one bad glob must not freeze the incremental index"
        );

        // Positive control: the rules that *are* well formed still apply.
        let ignored = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("ignored.py"));
        assert!(
            watch_event_paths(&root, ignored, &mut cache).is_empty(),
            "a genuinely ignored file must still be dropped"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// K-A1(b): an ignore verdict that could not be *computed* must not be
    /// spelled the same way as a verdict of "ignored".
    ///
    /// A `.gitignore` that is a symlink loop is the readable form of the cases
    /// the store already names as undecidable — "a symlink loop, a parent that
    /// lost `+x`, a stale handle on a network mount". Stamping it fails, the
    /// verdict fails, and the path was dropped with a `warn!` nobody reads.
    /// A redundant re-extract costs time; a dropped one costs correctness.
    #[cfg(unix)]
    #[test]
    fn an_uncomputable_ignore_verdict_admits_the_path_instead_of_dropping_it() {
        let root = scratch_root("undecidable");
        std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
        std::fs::write(root.join("ignored.py"), "def ignored(): pass\n").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/file.py"), "def f(): pass\n").unwrap();
        // A self-referential symlink: every `stat` of it returns ELOOP, so the
        // rule stamp — and with it the verdict — cannot be computed.
        std::os::unix::fs::symlink(".gitignore", root.join("sub/.gitignore")).unwrap();
        assert!(
            std::fs::metadata(root.join("sub/.gitignore")).is_err(),
            "the fixture must actually be unstattable"
        );
        let mut cache = IgnoreVerdictCache::default();

        let edited = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("sub/file.py"));
        assert_eq!(
            watch_event_paths(&root, edited, &mut cache),
            vec![root.join("sub/file.py").to_string_lossy().into_owned()],
            "an ignore check that could not run must admit the path, not drop it"
        );

        // Positive control: failing open must not disable the rules that can be
        // evaluated.
        let ignored = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("ignored.py"));
        assert!(
            watch_event_paths(&root, ignored, &mut cache).is_empty(),
            "a computable verdict of `ignored` must still drop the path"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An ignored file deleted and recreated stays ignored.
    ///
    /// The removal is the first lookup for the path, so its verdict comes from
    /// nothing being there: `absent_entry_verdict` fails open so deletion
    /// reconciliation can run. That answer described one instant, and caching
    /// it handed "not ignored" to the file recreated under the same name.
    #[test]
    fn a_deleted_ignored_file_is_still_ignored_when_it_is_recreated() {
        let root = scratch_root("deleted-ignored");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "generated.py\n").unwrap();
        let generated = root.join("generated.py");
        std::fs::write(&generated, "SECRET = 1\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();

        std::fs::remove_file(&generated).unwrap();
        let removed =
            notify::Event::new(EventKind::Remove(RemoveKind::File)).add_path(generated.clone());
        let _ = watch_event_paths(&root, removed, &mut cache);

        std::fs::write(&generated, "SECRET = 2\n").unwrap();
        let created =
            notify::Event::new(EventKind::Create(CreateKind::File)).add_path(generated.clone());
        assert!(
            watch_event_paths(&root, created, &mut cache).is_empty(),
            "the recreated ignored file was queued on the strength of the verdict its \
             deletion left behind"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A verdict that could not be reached because the entry kept moving is not
    /// an answer, so the path is held for a later verdict instead of queued at
    /// once: an ignored file that was moving would otherwise be indexed. Held,
    /// not dropped: it is handed to the debounce buffer.
    #[test]
    fn an_entry_that_keeps_moving_is_held_rather_than_queued_at_once() {
        let root = scratch_root("unsettled");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("agent.py"), "def owner(): pass\n").unwrap();
        let mut cache = IgnoreVerdictCache {
            verdict: |_, _, _, _| Ok(IgnoreVerdict::Unsettled),
            ..IgnoreVerdictCache::default()
        };
        let edited = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("agent.py"));
        assert_eq!(
            watch_event_paths(&root, edited, &mut cache),
            WatchPaths {
                queue: Vec::new(),
                hold: vec![root.join("agent.py").to_string_lossy().into_owned()],
            },
            "a path with no settled verdict must be held: not queued at once, not dropped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    std::thread_local! {
        /// The verdicts [`scripted_verdict`] gives, in order; `Unsettled` once
        /// they run out. Per test thread, so tests cannot see each other's.
        static SCRIPT: std::cell::RefCell<std::collections::VecDeque<IgnoreVerdict>> =
            const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
        /// How each scripted verdict was asked to read sibling churn, in order.
        static ASKED: std::cell::RefCell<Vec<SiblingChurn>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn scripted_verdict(
        _: &Path,
        _: &Path,
        _: bool,
        churn: SiblingChurn,
    ) -> anyhow::Result<IgnoreVerdict> {
        ASKED.with(|asked| asked.borrow_mut().push(churn));
        Ok(SCRIPT
            .with(|script| script.borrow_mut().pop_front())
            .unwrap_or(IgnoreVerdict::Unsettled))
    }

    fn scripted_cache(verdicts: Vec<IgnoreVerdict>) -> IgnoreVerdictCache {
        SCRIPT.with(|script| *script.borrow_mut() = verdicts.into());
        ASKED.with(|asked| asked.borrow_mut().clear());
        IgnoreVerdictCache {
            verdict: scripted_verdict,
            ..IgnoreVerdictCache::default()
        }
    }

    fn settled(ignored: bool) -> IgnoreVerdict {
        IgnoreVerdict::Settled {
            ignored,
            problems: Vec::new(),
        }
    }

    /// One held source file, as the watcher's loop holds it: an event whose
    /// verdict was unsettled, absorbed into the buffer.
    fn hold_one(tag: &str, cache: &mut IgnoreVerdictCache) -> (PathBuf, DebounceBuffer, String) {
        let root = scratch_root(tag);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("agent.py"), "def owner(): pass\n").unwrap();
        let held = root.join("agent.py").to_string_lossy().into_owned();
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(&root));
        let edited = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("agent.py"));
        let admitted = watch_event_paths(&root, edited, cache);
        buffer.absorb(admitted, Instant::now());
        assert!(
            buffer.holds_paths(),
            "a held path must keep the watcher busy, or status reads fresh over it"
        );
        (root, buffer, held)
    }

    /// Asked again at the next release, a held path that has settled as
    /// ignored is dropped there, and nothing is left held.
    #[test]
    fn a_held_path_that_settles_ignored_is_dropped_at_release() {
        let mut cache = scripted_cache(vec![IgnoreVerdict::Unsettled, settled(true)]);
        let (root, mut buffer, _) = hold_one("held-then-ignored", &mut cache);
        let batch = buffer.flush();
        assert_eq!(
            release_batch(&root, batch, &mut cache, &mut buffer, false),
            None
        );
        assert!(!buffer.holds_paths());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// And one that has settled as not ignored is delivered there.
    #[test]
    fn a_held_path_that_settles_admitted_is_delivered_at_release() {
        let mut cache = scripted_cache(vec![IgnoreVerdict::Unsettled, settled(false)]);
        let (root, mut buffer, held) = hold_one("held-then-admitted", &mut cache);
        let batch = buffer.flush();
        assert_eq!(
            release_batch(&root, batch, &mut cache, &mut buffer, false),
            Some(vec![held])
        );
        assert!(!buffer.holds_paths());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A held path is asked again at each release, a debounce window apart, a
    /// bounded number of times; a repeated event does not reset the count; and
    /// the last asking tolerates sibling churn, which is what settles an
    /// ignored file in a busy directory — or, as here, finds a file no rule
    /// names, which is then queued.
    #[test]
    fn a_held_path_is_asked_a_bounded_number_of_times_the_last_tolerating_churn() {
        let mut cache = scripted_cache(vec![
            IgnoreVerdict::Unsettled,
            IgnoreVerdict::Unsettled,
            IgnoreVerdict::Unsettled,
            settled(false),
        ]);
        let (root, mut buffer, held) = hold_one("never-settles", &mut cache);
        let start = Instant::now();
        for recheck in 1..MAX_UNSETTLED_RECHECKS {
            let batch = buffer.take_ready(start + Duration::from_secs(60 * u64::from(recheck)));
            assert!(batch.is_some(), "a held path must mature like any batch");
            assert_eq!(
                release_batch(&root, batch, &mut cache, &mut buffer, false),
                None,
                "recheck {recheck} of {MAX_UNSETTLED_RECHECKS} queued an unsettled path early"
            );
            assert_eq!(
                buffer.unsettled.get(&held).map(|held| held.rechecks),
                Some(recheck)
            );
        }
        // A repeated event for the path does not reset its count.
        buffer.hold(held.clone(), 0, Instant::now());
        assert_eq!(
            buffer.unsettled.get(&held).map(|held| held.rechecks),
            Some(MAX_UNSETTLED_RECHECKS - 1)
        );
        let batch = buffer.take_ready(start + Duration::from_secs(3_600));
        assert_eq!(
            release_batch(&root, batch, &mut cache, &mut buffer, false),
            Some(vec![held]),
            "a last asking that finds the file must queue it"
        );
        assert!(!buffer.holds_paths());
        let asked = ASKED.with(|asked| asked.borrow().clone());
        assert_eq!(
            asked,
            [
                SiblingChurn::Disturbs,
                SiblingChurn::Disturbs,
                SiblingChurn::Disturbs,
                SiblingChurn::Tolerated
            ],
            "every asking but the last reads churn strictly; the last tolerates it"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Unsettled means every walk missed the path, and a walk misses a
    /// non-ignored file only while it is moving; sibling churn never hides it.
    /// So running out of rechecks, or stopping, is no reason to queue it: that
    /// indexed ignored files whose directory was busy.
    #[test]
    fn a_path_that_never_settles_is_not_queued_at_exhaustion_or_stop() {
        let mut cache = scripted_cache(Vec::new());
        let (root, mut buffer, _) = hold_one("unsettled-exhausted", &mut cache);
        for recheck in 1..=MAX_UNSETTLED_RECHECKS {
            let batch = buffer.flush();
            assert!(batch.is_some(), "recheck {recheck}: the path was not held");
            assert_eq!(
                release_batch(&root, batch, &mut cache, &mut buffer, false),
                None,
                "recheck {recheck} of {MAX_UNSETTLED_RECHECKS} queued an unsettled path"
            );
        }
        assert!(!buffer.holds_paths(), "exhausted, the path must be let go");
        let _ = std::fs::remove_dir_all(&root);

        let mut cache = scripted_cache(Vec::new());
        let (root, mut buffer, _) = hold_one("unsettled-at-stop", &mut cache);
        let batch = buffer.flush();
        assert_eq!(
            release_batch(&root, batch, &mut cache, &mut buffer, true),
            None,
            "stopping queued an unsettled path"
        );
        assert!(!buffer.holds_paths());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A boundary marker (`.git`, `.jj`) is a directory or a gitfile, and its
    /// appearing or going away moves what the rules say: `vendor/.git` takes
    /// `vendor/` out from under the root's `.gitignore`. So a rule entry's
    /// stamp must tell a directory from nothing at all.
    #[test]
    fn a_rule_entry_stamp_tells_a_directory_from_nothing() {
        let root = scratch_root("stamp-kind");
        std::fs::create_dir_all(root.join("vendor")).unwrap();
        let marker = root.join("vendor/.git");
        let missing = stamp_ignore_rule(marker.clone()).unwrap();
        std::fs::create_dir(&marker).unwrap();
        let directory = stamp_ignore_rule(marker.clone()).unwrap();
        assert_ne!(
            missing, directory,
            "a boundary directory appearing left its stamp unchanged"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    static SLOW_RELEASE_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// An ordinary release spends at most its budget asking held paths again;
    /// the ones it did not reach stay held with their recheck counts as they
    /// were, for the next release, rather than holding the watch loop.
    #[test]
    fn an_ordinary_release_asks_within_its_budget_and_carries_the_rest() {
        fn slow(_: &Path, _: &Path, _: bool, _: SiblingChurn) -> anyhow::Result<IgnoreVerdict> {
            SLOW_RELEASE_CALLS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            Ok(IgnoreVerdict::Unsettled)
        }
        let root = scratch_root("release-budget");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let mut cache = IgnoreVerdictCache {
            verdict: slow,
            ..IgnoreVerdictCache::default()
        };
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(&root));
        for index in 0..10 {
            let path = root.join(format!("held_{index}.py"));
            std::fs::write(&path, "pass\n").unwrap();
            buffer.hold(path.to_string_lossy().into_owned(), 0, Instant::now());
        }
        let started = Instant::now();
        let released = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, false);
        let took = started.elapsed();
        assert_eq!(released, None, "nothing settled, so nothing is delivered");
        assert!(
            took < Duration::from_secs(3),
            "an ordinary release asked for {took:?}, past its budget"
        );
        let asked = SLOW_RELEASE_CALLS.load(Ordering::SeqCst);
        assert!(asked < 10, "the budget did not cut the release short");
        let held = buffer.flush().expect("every path is still held").unsettled;
        assert_eq!(held.len(), 10, "a path was dropped: {held:?}");
        assert_eq!(
            held.values().filter(|held| held.rechecks == 1).count(),
            asked,
            "each path asked counts one recheck: {held:?}"
        );
        assert_eq!(
            held.values().filter(|held| held.rechecks == 0).count(),
            10 - asked,
            "a path carried over is charged no recheck: {held:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A save by rename (write a temporary file, rename it over the rule)
    /// can keep the length, and land inside one modification-time tick of the
    /// file it replaces; the new inode is what tells the two apart.
    #[cfg(unix)]
    #[test]
    fn a_same_length_save_by_rename_changes_the_rule_stamp() {
        let root = scratch_root("rename-save");
        std::fs::create_dir_all(&root).unwrap();
        let rule = root.join(".gitignore");
        std::fs::write(&rule, "a.py\n").unwrap();
        let modified = std::fs::metadata(&rule).unwrap().modified().unwrap();
        let before = stamp_ignore_rule(rule.clone()).unwrap();
        let saved = root.join(".gitignore.tmp");
        std::fs::write(&saved, "b.py\n").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&saved)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::rename(&saved, &rule).unwrap();
        let metadata = std::fs::metadata(&rule).unwrap();
        assert_eq!(
            (metadata.len(), metadata.modified().unwrap()),
            (5, modified),
            "fixture precondition: same length, same modification time"
        );
        let after = stamp_ignore_rule(rule.clone()).unwrap();
        assert_ne!(
            before, after,
            "a save by rename left the rule's stamp unchanged"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    std::thread_local! {
        /// The paths [`slow_and_recorded`] was asked about, in order.
        static ASKED_PATHS: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn slow_and_recorded(
        _: &Path,
        path: &Path,
        _: bool,
        _: SiblingChurn,
    ) -> anyhow::Result<IgnoreVerdict> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        ASKED_PATHS.with(|asked| asked.borrow_mut().push(name));
        std::thread::sleep(Duration::from_millis(250));
        Ok(IgnoreVerdict::Unsettled)
    }

    /// Releases ask the paths that have waited longest first, so a held path
    /// is reached however many arrive after it. `z_late.py` sorts after every
    /// other path, and more of those arrive before each release than its
    /// budget can ask about; in path order it would never be asked.
    #[test]
    fn every_held_path_is_reached_however_many_arrive_after_it() {
        let root = scratch_root("held-order");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        ASKED_PATHS.with(|asked| asked.borrow_mut().clear());
        let mut cache = IgnoreVerdictCache {
            verdict: slow_and_recorded,
            ..IgnoreVerdictCache::default()
        };
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(&root));
        let late = root.join("z_late.py");
        std::fs::write(&late, "pass\n").unwrap();
        buffer.hold(late.to_string_lossy().into_owned(), 0, Instant::now());
        for release in 0..2 {
            for index in 0..12 {
                let early = root.join(format!("a_{release}_{index:02}.py"));
                std::fs::write(&early, "pass\n").unwrap();
                buffer.hold(early.to_string_lossy().into_owned(), 0, Instant::now());
            }
            release_batch(&root, buffer.flush(), &mut cache, &mut buffer, false);
        }
        let asked = ASKED_PATHS.with(|asked| asked.borrow().clone());
        assert!(
            asked.len() < 2 * 13,
            "fixture precondition: the budget must leave paths unasked: {asked:?}"
        );
        assert!(
            asked.iter().any(|name| name == "z_late.py"),
            "the path held first was never asked: {asked:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    std::thread_local! {
        /// What each churn-tolerant read [`strict_reads_disturbed`] made
        /// answered: whether the file is ignored.
        static TOLERATED_ANSWERS: std::cell::RefCell<Vec<Option<bool>>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    /// The kernel's verdict, except that every strict read is disturbed:
    /// what a strict read of a file among churning siblings answers, by
    /// construction rather than by racing the filesystem's ctime.
    fn strict_reads_disturbed(
        root: &Path,
        path: &Path,
        is_dir: bool,
        churn: SiblingChurn,
    ) -> anyhow::Result<IgnoreVerdict> {
        ASKED.with(|asked| asked.borrow_mut().push(churn));
        match churn {
            SiblingChurn::Disturbs => Ok(IgnoreVerdict::Unsettled),
            SiblingChurn::Tolerated => {
                let verdict = ignore_verdict_with(root, path, is_dir, churn)?;
                TOLERATED_ANSWERS.with(|answers| answers.borrow_mut().push(verdict.ignored()));
                Ok(verdict)
            }
        }
    }

    /// The review's case, on every filesystem: `gen/` is not ignored,
    /// `*_pb2.py` is, and every strict read of `gen/x_pb2.py` is disturbed by
    /// its churning siblings. The path is held through its rechecks; the last
    /// asking tolerates the churn, reads it as ignored on the real tree, and
    /// does not queue it — at exhaustion and at stop alike.
    #[test]
    fn an_ignored_file_whose_strict_reads_are_disturbed_is_not_queued_at_exhaustion_or_stop() {
        let root = scratch_root("disturbed-strict-reads");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("gen")).unwrap();
        std::fs::write(root.join(".gitignore"), "*_pb2.py\n").unwrap();
        std::fs::write(root.join("gen/x_pb2.py"), "X = 1\n").unwrap();
        let target = root.join("gen/x_pb2.py").to_string_lossy().into_owned();
        ASKED.with(|asked| asked.borrow_mut().clear());
        TOLERATED_ANSWERS.with(|answers| answers.borrow_mut().clear());
        let mut cache = IgnoreVerdictCache {
            verdict: strict_reads_disturbed,
            ..IgnoreVerdictCache::default()
        };
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(&root));
        buffer.hold(target.clone(), 0, Instant::now());
        for recheck in 1..MAX_UNSETTLED_RECHECKS {
            let released = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, false);
            assert_eq!(released, None, "recheck {recheck} queued a disturbed path");
            assert_eq!(
                buffer.unsettled.get(&target).map(|held| held.rechecks),
                Some(recheck),
                "a disturbed strict read must hold the path"
            );
        }
        let at_exhaustion = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, false);
        assert_eq!(at_exhaustion, None, "queued at its last recheck");
        assert!(
            !buffer.holds_paths(),
            "the last recheck must let the path go"
        );
        let mut expected = vec![SiblingChurn::Disturbs; MAX_UNSETTLED_RECHECKS as usize - 1];
        expected.push(SiblingChurn::Tolerated);
        assert_eq!(ASKED.with(|asked| asked.borrow().clone()), expected);

        buffer.hold(target.clone(), 0, Instant::now());
        let at_stop = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, true);
        assert_eq!(at_stop, None, "queued at stop");
        assert!(!buffer.holds_paths());
        expected.push(SiblingChurn::Tolerated);
        assert_eq!(ASKED.with(|asked| asked.borrow().clone()), expected);
        assert_eq!(
            TOLERATED_ANSWERS.with(|answers| answers.borrow().clone()),
            vec![Some(true), Some(true)],
            "the tolerated read must settle the file as ignored"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The same case with real churn, where the filesystem can show it to a
    /// strict read. A strict walk sees a sibling come and go only through the
    /// directory's ctime, so it needs a ctime that moves between walks of a
    /// few hundred microseconds: APFS has one, and Linux from 6.13 (multigrain
    /// timestamps); before 6.13 ctime moves on the coarse kernel tick, a walk
    /// rarely straddles one, and the precondition below fails rather than
    /// letting this test pass without exercising anything. The test above
    /// covers the logic everywhere.
    #[test]
    #[cfg_attr(
        not(target_os = "macos"),
        ignore = "needs a ctime that sees a sibling come and go within one walk; \
                  see an_ignored_file_whose_strict_reads_are_disturbed_is_not_queued_at_exhaustion_or_stop"
    )]
    fn an_ignored_file_among_churning_siblings_is_not_queued_at_exhaustion_or_stop() {
        use std::sync::atomic::AtomicBool;
        let root = scratch_root("churning-siblings");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("gen")).unwrap();
        std::fs::write(root.join(".gitignore"), "*_pb2.py\n").unwrap();
        std::fs::write(root.join("gen/x_pb2.py"), "X = 1\n").unwrap();
        let target = root.join("gen/x_pb2.py").to_string_lossy().into_owned();
        let stop = Arc::new(AtomicBool::new(false));
        let churn = {
            let (gen, stop) = (root.join("gen"), Arc::clone(&stop));
            std::thread::spawn(move || {
                let mut index = 0u64;
                while !stop.load(Ordering::SeqCst) {
                    index += 1;
                    let scratch = gen.join(format!("tmp-{index}.py"));
                    let _ = std::fs::write(&scratch, "pass\n");
                    let _ = std::fs::remove_file(&scratch);
                }
            })
        };
        // Precondition, measured: a strict read sees the churn. Without it the
        // asking below never needs to tolerate anything, and the test would
        // pass without exercising it, so it fails here instead.
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut strictly_unsettled = false;
        while !strictly_unsettled && Instant::now() < deadline {
            strictly_unsettled = matches!(
                ignore_verdict_with(&root, Path::new(&target), false, SiblingChurn::Disturbs),
                Ok(IgnoreVerdict::Unsettled)
            );
        }
        assert!(
            strictly_unsettled,
            "fixture precondition: in 2 s of strict reads, none saw the siblings churn. A strict \
             walk sees a sibling come and go only through the directory's ctime; on Linux \
             before 6.13 ctime moves on the coarse kernel tick and a walk rarely straddles one. \
             This variant needs nanosecond ctime (APFS, Linux 6.13+); the disturbed-strict-reads \
             test covers the logic without it."
        );
        let mut cache = IgnoreVerdictCache::default();
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(&root));
        buffer.hold(target.clone(), MAX_UNSETTLED_RECHECKS - 1, Instant::now());
        let at_exhaustion = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, false);
        buffer.hold(target.clone(), 0, Instant::now());
        let at_stop = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, true);
        stop.store(true, Ordering::SeqCst);
        churn.join().unwrap();
        assert_eq!(at_exhaustion, None, "queued at its last recheck");
        assert_eq!(at_stop, None, "queued at stop");
        assert!(!buffer.holds_paths());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Stopping is the last release: a held path is asked once more, tolerating
    /// sibling churn, and queued if that asking finds it.
    #[test]
    fn stopping_asks_a_held_path_once_more_and_queues_it_if_a_walk_finds_it() {
        let mut cache = scripted_cache(vec![IgnoreVerdict::Unsettled, settled(false)]);
        let (root, mut buffer, held) = hold_one("held-at-stop", &mut cache);
        let batch = buffer.flush();
        assert_eq!(
            release_batch(&root, batch, &mut cache, &mut buffer, true),
            Some(vec![held])
        );
        assert!(!buffer.holds_paths());
        assert_eq!(
            ASKED.with(|asked| asked.borrow().last().copied()),
            Some(SiblingChurn::Tolerated)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    static SLOW_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    /// Stopping spends at most its budget asking held paths again, and drops
    /// the ones it did not reach rather than queueing them or waiting on.
    #[test]
    fn stopping_asks_held_paths_within_its_budget_and_drops_the_rest() {
        fn slow(_: &Path, _: &Path, _: bool, _: SiblingChurn) -> anyhow::Result<IgnoreVerdict> {
            SLOW_CALLS.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(400));
            Ok(IgnoreVerdict::Unsettled)
        }
        let root = scratch_root("stop-budget");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let mut cache = IgnoreVerdictCache {
            verdict: slow,
            ..IgnoreVerdictCache::default()
        };
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(&root));
        for index in 0..10 {
            let path = root.join(format!("held_{index}.py"));
            std::fs::write(&path, "pass\n").unwrap();
            buffer.hold(path.to_string_lossy().into_owned(), 0, Instant::now());
        }
        let started = Instant::now();
        let released = release_batch(&root, buffer.flush(), &mut cache, &mut buffer, true);
        let took = started.elapsed();
        assert_eq!(
            released, None,
            "a held path with no answer was queued at stop"
        );
        assert!(!buffer.holds_paths());
        let calls = SLOW_CALLS.load(Ordering::SeqCst);
        assert!(
            calls < 10,
            "all {calls} held paths were asked: the stop budget was not applied"
        );
        assert!(
            took < RECHECK_BUDGET + Duration::from_secs(1),
            "stopping took {took:?} asking held paths"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Drive the real watch loop over one queued edit to `agent.py` with an
    /// injected verdict source, stopping it after `stop_after`, and return
    /// every batch it delivered.
    fn loop_with_verdict(
        tag: &str,
        verdict: VerdictSource,
        debounce: Duration,
        stop_after: Duration,
    ) -> (PathBuf, Vec<Vec<String>>) {
        let root = scratch_root(tag);
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join("agent.py"), "def owner(): pass\n").unwrap();
        let (tx, rx) = sync_channel(WATCH_QUEUE_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        offer_watch_event(
            &tx,
            &overflowed,
            &WatchBacklog::default(),
            Ok(
                notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(root.join("agent.py")),
            ),
        );
        let (stop_tx, stop_rx) = channel();
        let (batches_tx, batches_rx) = channel();
        let loop_root = root.clone();
        let thread = std::thread::spawn(move || {
            run_watch_loop_with_fallback(
                &loop_root,
                rx,
                stop_rx,
                &overflowed,
                &WatchBacklog::default(),
                debounce,
                FallbackState::disabled(),
                IgnoreVerdictCache {
                    verdict,
                    ..IgnoreVerdictCache::default()
                },
                Arc::new(Mutex::new(None)),
                true,
                WatchConfig::default(),
                Arc::new(WatcherHealthState::default()),
                #[cfg(target_os = "linux")]
                None,
                move |paths| {
                    let _ = batches_tx.send(paths);
                },
            );
        });
        std::thread::sleep(stop_after);
        let _ = stop_tx.send(());
        drop(tx);
        thread.join().expect("the watch loop must stop cleanly");
        (root, batches_rx.try_iter().collect())
    }

    static NEVER_SETTLES_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Through the real loop: a path that never settles is held across the
    /// event and every debounce release, asked again at each, and never
    /// queued. It is unsettled only because every walk missed it, which is
    /// what an ignored file does; queueing it indexed ignored files.
    #[test]
    fn the_watch_loop_holds_a_never_settling_path_and_never_queues_it() {
        fn never_settles(
            _: &Path,
            _: &Path,
            _: bool,
            _: SiblingChurn,
        ) -> anyhow::Result<IgnoreVerdict> {
            NEVER_SETTLES_CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(IgnoreVerdict::Unsettled)
        }
        let (root, batches) = loop_with_verdict(
            "loop-never-settles",
            never_settles,
            Duration::from_millis(50),
            Duration::from_secs(3),
        );
        assert!(
            batches.is_empty(),
            "a path that never settled was queued: {batches:?}"
        );
        let calls = NEVER_SETTLES_CALLS.load(Ordering::SeqCst);
        assert!(
            calls > MAX_UNSETTLED_RECHECKS as usize,
            "the held path was asked {calls} time(s); the event and every recheck must ask"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    static HELD_AT_STOP_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Through the real loop: stopping asks a held path once more, and does
    /// not queue it when that answer is still no answer. The debounce
    /// outlives the test, so the only recheck is the stop path's.
    #[test]
    fn the_watch_loop_asks_a_held_path_again_at_stop_and_does_not_queue_it() {
        fn held_at_stop(
            _: &Path,
            _: &Path,
            _: bool,
            _: SiblingChurn,
        ) -> anyhow::Result<IgnoreVerdict> {
            HELD_AT_STOP_CALLS.fetch_add(1, Ordering::SeqCst);
            Ok(IgnoreVerdict::Unsettled)
        }
        let (root, batches) = loop_with_verdict(
            "loop-held-at-stop",
            held_at_stop,
            Duration::from_secs(30),
            Duration::from_millis(900),
        );
        assert!(
            batches.is_empty(),
            "a path still unsettled at stop was queued: {batches:?}"
        );
        assert!(
            HELD_AT_STOP_CALLS.load(Ordering::SeqCst) >= 2,
            "the stop path did not ask the held path again"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    static SETTLES_IGNORED_CALLS: std::sync::atomic::AtomicUsize =
        std::sync::atomic::AtomicUsize::new(0);

    /// Through the real loop: a path held because it was moving, which then
    /// settles as ignored at its first recheck, is never queued.
    #[test]
    fn the_watch_loop_drops_a_held_path_that_settles_ignored() {
        fn unsettled_then_ignored(
            _: &Path,
            _: &Path,
            _: bool,
            _: SiblingChurn,
        ) -> anyhow::Result<IgnoreVerdict> {
            Ok(
                if SETTLES_IGNORED_CALLS.fetch_add(1, Ordering::SeqCst) == 0 {
                    IgnoreVerdict::Unsettled
                } else {
                    IgnoreVerdict::Settled {
                        ignored: true,
                        problems: Vec::new(),
                    }
                },
            )
        }
        let (root, batches) = loop_with_verdict(
            "loop-settles-ignored",
            unsettled_then_ignored,
            Duration::from_millis(50),
            Duration::from_secs(1),
        );
        assert!(
            SETTLES_IGNORED_CALLS.load(Ordering::SeqCst) >= 2,
            "the held path was never asked again"
        );
        assert!(
            batches.is_empty(),
            "a held path that settled as ignored was queued: {batches:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A path that keeps moving must not hold back a settled edit batched with
    /// it: holds do not restart the quiet window, and the edit is delivered at
    /// its own time while the moving path is held for the next release.
    #[test]
    fn a_held_path_does_not_delay_a_settled_edit() {
        let start = Instant::now();
        let mut buffer = DebounceBuffer::new(
            Duration::from_secs(2),
            whole_tree_rescan(Path::new("/tmp/devmap-debounce-fixture")),
        );
        buffer.push(["real.py"], start);
        for step in 1..=9u64 {
            buffer.hold(
                "moving.py".to_string(),
                0,
                start + Duration::from_millis(200 * step),
            );
        }
        let batch = buffer
            .take_ready(start + Duration::from_secs(2))
            .expect("the settled edit must mature at its own time");
        assert_eq!(batch.paths, ["real.py".to_string()]);
        assert_eq!(
            batch.unsettled.get("moving.py").map(|held| held.rechecks),
            Some(0)
        );
    }

    /// A name whose bytes are not UTF-8 must be refused, not fabricated into a
    /// different path.
    ///
    /// The queue is string-keyed, and so is every stored extraction. The
    /// watcher answered that by lossily converting, which does not produce the
    /// path — it produces a *different* one, with `U+FFFD` where the bytes
    /// were, naming a file that does not exist. The drain then found no such
    /// file, took its `!exists()` branch, and recorded a **deletion** of a path
    /// nothing had ever indexed. So an edit to a real file arrived at the store
    /// as the removal of an imaginary one, and nothing anywhere recorded that
    /// the real file had gone unindexed.
    ///
    /// `collect_sources_with_report` already refuses these
    /// (`DiscoverySkipReason::NonUtf8Path`) and the connect-time sweep already
    /// logs the refusal. This is the same fact reaching the queue by the other
    /// producer, and it gets the same answer.
    /// The fixture is a path that does not exist, which is the shape this
    /// reaches the watcher in on macOS — APFS rejects a non-UTF-8 name with
    /// `EILSEQ`, so only removals and events for names created elsewhere can
    /// carry one. On Linux the same name is an ordinary file and the create and
    /// modify events carry it too; both take this branch of
    /// `admitted_watch_path`, and both used to fabricate.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_path_is_refused_rather_than_fabricated() {
        use std::os::unix::ffi::OsStrExt;

        let root = scratch_root("non-utf8");
        // `caf<0xE9>.py`: latin-1 `é`, which is not valid UTF-8.
        let path = root.join(std::ffi::OsStr::from_bytes(b"caf\xe9.py"));
        assert!(
            path.to_str().is_none(),
            "the fixture must actually be unrepresentable"
        );
        let mut cache = IgnoreVerdictCache::default();

        assert_eq!(
            admitted_watch_path(&root, &path, &mut cache, Attempt::MayHold),
            Admission::Refuse,
            "a path that cannot be a queue entry must be refused; the lossy \
             spelling names a file that does not exist, and the drain reconciles \
             that as a deletion"
        );

        // Positive control: refusing the unrepresentable must not start
        // refusing the ordinary.
        let ordinary = root.join("cafe.py");
        std::fs::write(&ordinary, "def cafe():\n    return 1\n").unwrap();
        assert_eq!(
            admitted_watch_path(&root, &ordinary, &mut cache, Attempt::MayHold),
            Admission::Queue(ordinary.to_string_lossy().into_owned()),
            "a representable source is still queued"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// On Unix `\` is an ordinary byte of a file name. The watcher folded it
    /// to `/` before classifying, so an edit to `src/a\b.py` was admitted as a
    /// source under the spelling of the real `src/a/b.py`. Discovery refuses
    /// that name (`devmap_extract::repo_relative_key`); the watcher refuses it
    /// the same way rather than queueing a path the walk would never index.
    #[cfg(unix)]
    #[test]
    fn a_backslash_name_on_unix_is_refused_as_discovery_refuses_it() {
        let root = scratch_root("backslash");
        std::fs::create_dir_all(root.join("src/a")).unwrap();
        let real = root.join("src/a/b.py");
        let impostor = root.join("src/a\\b.py");
        std::fs::write(&real, "def real():\n    return 1\n").unwrap();
        std::fs::write(&impostor, "def impostor():\n    return 2\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();

        assert_eq!(
            admitted_watch_path(&root, &impostor, &mut cache, Attempt::MayHold),
            Admission::Refuse,
            "a name discovery refuses must not be queued under any spelling"
        );
        assert_eq!(
            admitted_watch_path(&root, &real, &mut cache, Attempt::MayHold),
            Admission::Queue(real.to_string_lossy().into_owned()),
            "the real path keeps its entry"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// A refused event must reach the daemon as a whole-tree rescan, ahead of
    /// everything the queue still holds.
    ///
    /// The event queue is a `sync_channel` and the notify callback `try_send`s
    /// into it, because blocking the thread the OS delivers on is precisely how
    /// events get dropped. That makes a full queue a *refusal*, and a refused
    /// event is lost coverage — which must never be indistinguishable from a
    /// quiet tree (K-A3).
    ///
    /// Staged without the OS: `offer_watch_event` is the producer the notify
    /// callback calls and `run_watch_loop` is the consumer thread, so the
    /// overflow can be produced by filling the queue directly instead of hoping
    /// a real `git checkout` outruns a real consumer. The loop is driven with a
    /// zero debounce so the flush is a function of the events, not of elapsed
    /// time — this asserts ordering and content, never a duration.
    #[test]
    fn a_refused_event_becomes_a_rescan_ahead_of_the_queued_batch() {
        let root = scratch_root("overflow");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();
        let edited = || {
            Ok(
                notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(root.join("src/a.py")),
            )
        };

        let (tx, rx) = sync_channel(WATCH_QUEUE_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));

        for filled in 0..WATCH_QUEUE_CAPACITY {
            offer_watch_event(&tx, &overflowed, &WatchBacklog::default(), edited());
            assert!(
                !overflowed.load(Ordering::Relaxed),
                "the queue still had room at {filled} of {WATCH_QUEUE_CAPACITY}; \
                 an overflow flag that trips early would ask for a whole-tree \
                 rescan on every busy moment"
            );
        }
        offer_watch_event(&tx, &overflowed, &WatchBacklog::default(), edited());
        assert!(
            overflowed.load(Ordering::Relaxed),
            "the {}st event has nowhere to go and must be recorded as refused, \
             not dropped in silence",
            WATCH_QUEUE_CAPACITY + 1
        );

        let (stop_tx, stop_rx) = channel();
        let (batches_tx, batches_rx) = channel();
        let loop_root = root.clone();
        let loop_flag = Arc::clone(&overflowed);
        let thread = std::thread::spawn(move || {
            run_watch_loop(
                &loop_root,
                rx,
                stop_rx,
                &loop_flag,
                &WatchBacklog::default(),
                Duration::ZERO,
                move |paths| {
                    let _ = batches_tx.send(paths);
                },
            );
        });

        let first = batches_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the loop must deliver the refusal's answer");
        assert_eq!(
            first,
            whole_tree_rescan(&root),
            "the first thing delivered after a refusal must be the whole-tree \
             rescan: the individual paths still queued behind it cannot cover \
             the events that were turned away, and flushing them first lets the \
             batch land as though the queue had never overflowed"
        );
        assert!(
            !overflowed.load(Ordering::Relaxed),
            "and the flag must be consumed, or every later tick re-requests a \
             rescan that already ran"
        );

        let _ = stop_tx.send(());
        drop(tx);
        thread.join().expect("the watch loop must stop cleanly");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A batch still inside the debounce window is delivered on the way out.
    ///
    /// The debounce holds an observed edit in memory for `DEBOUNCE` (2 s), and
    /// the store's pending queue is the only place that edit is ever written
    /// down. The loop's stop path broke straight out of the loop, so everything
    /// the buffer was holding went with the thread — and the daemon says the
    /// opposite as it goes:
    ///
    /// ```text
    /// INFO SIGTERM received; releasing the IPC endpoint and exiting
    ///      (pending work stays queued in the store)
    /// ```
    ///
    /// Measured against the pre-fix release binary: a file edited, `SIGTERM`
    /// 500 ms later, and then, with no daemon left running,
    ///
    /// ```text
    /// gen=1 nodes=60 fresh=True pending=0 degraded=None
    /// ADDED_DURING_DEBOUNCE present in the index: False
    /// ```
    ///
    /// The next daemon's connect-time sweep does eventually re-find it by
    /// content hash, so this is a window rather than a permanent loss — but it
    /// is a window in which every reader is told the index is current, and
    /// nothing has to start a daemon to be told that. An editor that saves and a
    /// tool that restarts the daemon are the ordinary way to land in it.
    ///
    /// `Duration::from_secs(30)` as the debounce, so the flush under test can
    /// only be the shutdown one: nothing else could have matured in the
    /// milliseconds this test runs for.
    #[test]
    fn a_debounced_batch_is_delivered_when_the_watcher_is_told_to_stop() {
        let root = scratch_root("shutdown-flush");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();

        let (tx, rx) = sync_channel(WATCH_QUEUE_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        offer_watch_event(
            &tx,
            &overflowed,
            &WatchBacklog::default(),
            Ok(
                notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(root.join("src/a.py")),
            ),
        );

        let (stop_tx, stop_rx) = channel();
        let (batches_tx, batches_rx) = channel();
        let loop_root = root.clone();
        let loop_flag = Arc::clone(&overflowed);
        let thread = std::thread::spawn(move || {
            run_watch_loop(
                &loop_root,
                rx,
                stop_rx,
                &loop_flag,
                &WatchBacklog::default(),
                // Far longer than this test lives, so a delivery here is the
                // shutdown flush and cannot be the debounce maturing.
                Duration::from_secs(30),
                move |paths| {
                    let _ = batches_tx.send(paths);
                },
            );
        });

        // Let the loop take the event off the queue and into the buffer. The
        // receive poll is 250 ms; this is comfortably past it, and the assertion
        // below distinguishes "not yet buffered" from "dropped" by failing with
        // a timeout either way — which is the honest outcome for both.
        std::thread::sleep(Duration::from_millis(900));
        assert!(
            batches_rx.try_recv().is_err(),
            "fixture precondition: with a 30 s debounce nothing may have been \
             delivered yet, or this test is measuring the ordinary flush"
        );

        let _ = stop_tx.send(());
        let delivered = batches_rx.recv_timeout(Duration::from_secs(10)).expect(
            "a watcher told to stop must hand over what it is holding. The daemon \
             logs `pending work stays queued in the store` as it exits, and the \
             store's queue is the only place a debounced edit is ever written \
             down — dropped here, the edit is absent from the index while \
             `status` reports `is_fresh: true` to every reader until some later \
             daemon's connect-time sweep happens to re-find it",
        );
        assert_eq!(
            delivered,
            vec![root.join("src/a.py").to_string_lossy().into_owned()],
            "and it must hand over the paths themselves, not a rescan"
        );

        drop(tx);
        thread.join().expect("the watch loop must stop cleanly");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The OFF direction: stopping an empty watcher delivers nothing.
    ///
    /// Without this, a shutdown flush that unconditionally called the callback
    /// would pass the test above while enqueueing an empty batch on every clean
    /// exit — and `run_loop`'s callback treats a non-empty batch as a reason to
    /// touch the activity clock, so an empty one is not merely wasteful.
    #[test]
    fn stopping_a_watcher_that_is_holding_nothing_delivers_nothing() {
        let root = scratch_root("shutdown-flush-empty");
        let (tx, rx) = sync_channel(WATCH_QUEUE_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = channel();
        let (batches_tx, batches_rx) = channel();
        let loop_root = root.clone();
        let loop_flag = Arc::clone(&overflowed);
        let thread = std::thread::spawn(move || {
            run_watch_loop(
                &loop_root,
                rx,
                stop_rx,
                &loop_flag,
                &WatchBacklog::default(),
                Duration::from_secs(30),
                move |paths| {
                    let _ = batches_tx.send(paths);
                },
            );
        });

        std::thread::sleep(Duration::from_millis(400));
        let _ = stop_tx.send(());
        drop(tx);
        thread.join().expect("the watch loop must stop cleanly");
        assert!(
            batches_rx.try_recv().is_err(),
            "a watcher holding nothing must deliver nothing on the way out"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The OFF direction: a queue with room never sets the flag, and the loop
    /// delivers the itemised paths rather than a rescan.
    #[test]
    fn an_unrefused_queue_delivers_itemised_paths() {
        let root = scratch_root("no-overflow");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "def a():\n    return 1\n").unwrap();

        let (tx, rx) = sync_channel(WATCH_QUEUE_CAPACITY);
        let overflowed = Arc::new(AtomicBool::new(false));
        offer_watch_event(
            &tx,
            &overflowed,
            &WatchBacklog::default(),
            Ok(
                notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
                    .add_path(root.join("src/a.py")),
            ),
        );
        assert!(!overflowed.load(Ordering::Relaxed));

        let (stop_tx, stop_rx) = channel();
        let (batches_tx, batches_rx) = channel();
        let loop_root = root.clone();
        let loop_flag = Arc::clone(&overflowed);
        let thread = std::thread::spawn(move || {
            run_watch_loop(
                &loop_root,
                rx,
                stop_rx,
                &loop_flag,
                &WatchBacklog::default(),
                Duration::ZERO,
                move |paths| {
                    let _ = batches_tx.send(paths);
                },
            );
        });

        let first = batches_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the loop must deliver the edit");
        assert_eq!(
            first,
            vec![root.join("src/a.py").to_string_lossy().into_owned()],
            "one edit is one edit, not a reason to re-index the tree"
        );

        let _ = stop_tx.send(());
        drop(tx);
        thread.join().expect("the watch loop must stop cleanly");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A batch whose every path was filtered out must not move the debounce
    /// window.
    ///
    /// The watcher filters each raw event through ignore rules before pushing
    /// it, and a busy tree produces far more filtered-out events than real
    /// ones — gitignored build output, editor churn, dependency trees. `push`
    /// stamped `last_event` even for an empty batch, so continuous noise reset
    /// the silence timer forever and a real edit behind the noise was never
    /// flushed: the watcher looked alive while indexing nothing until the
    /// noise happened to pause longer than the debounce.
    #[test]
    fn empty_batches_must_not_extend_the_debounce_window() {
        let start = Instant::now();
        let mut buffer = DebounceBuffer::new(
            Duration::from_secs(2),
            whole_tree_rescan(std::path::Path::new("/tmp/devmap-debounce-fixture")),
        );
        buffer.push(["real.py"], start);

        // Ten seconds of fully-filtered event batches, 200 ms apart. Each one
        // used to re-stamp `last_event`, pushing eligibility ten seconds out.
        for step in 1..=50usize {
            let empty: Vec<String> = Vec::new();
            buffer.push(empty, start + Duration::from_millis(200 * step as u64));
        }

        assert_eq!(
            buffer
                .take_ready(start + Duration::from_secs(2))
                .unwrap()
                .paths,
            ["real.py".to_string()],
            "empty batches must not extend the debounce window; \
             filtered noise must not starve real edits"
        );
    }

    /// End to end: sustained gitignored churn must not delay delivery of a
    /// real source edit past the debounce window, and shutdown must still be
    /// observed while the churn is running.
    ///
    /// This is the regression form of the starvation above: the noise keeps
    /// flowing for the whole test, so the old flush path (evaluate readiness
    /// only when the event channel goes quiet) never got a chance to run even
    /// though the real edit had been quiet for longer than the debounce.
    #[test]
    fn sustained_filtered_noise_does_not_starve_a_real_edit_or_shutdown() {
        let root = std::env::temp_dir().join(format!(
            "devmap-noise-starve-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join(".gitignore"), "noise.txt\n").unwrap();
        std::fs::write(root.join("main.py"), "def first(): pass\n").unwrap();

        let (tx, rx) = mpsc::channel();
        let handle = start_file_watcher(&root, move |paths| tx.send(paths).unwrap()).unwrap();

        let noise_root = root.clone();
        let stop_noise = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop_noise);
        let noise_thread = std::thread::spawn(move || {
            let mut round = 0u32;
            // ~9 s of continuous ignored-file churn, faster than the 250 ms
            // receive window: the event channel never goes quiet on its own.
            while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                round += 1;
                let _ = std::fs::write(noise_root.join("noise.txt"), format!("noise {round}\n"));
                std::thread::sleep(Duration::from_millis(100));
            }
        });

        // The real edit lands shortly after the noise starts, then stays
        // quiet far longer than the debounce.
        std::thread::sleep(Duration::from_millis(300));
        let edit_at = Instant::now();
        if crate::diag::enabled() {
            crate::diag::event("t0_main_py_write", "");
        }
        std::fs::write(root.join("main.py"), "def second(): pass\n").unwrap();

        let deadline = edit_at + Duration::from_secs(6);
        let mut delivered = false;
        while Instant::now() < deadline {
            if let Ok(paths) = rx.recv_timeout(Duration::from_millis(250)) {
                if crate::diag::enabled() {
                    crate::diag::event("t5_batch_seen", &format!("{paths:?}"));
                }
                if paths.iter().any(|path| path.ends_with("main.py")) {
                    delivered = true;
                    break;
                }
            }
        }
        assert!(
            delivered,
            "a real edit must flush within the debounce window even while \
             filtered noise keeps arriving"
        );

        // Shutdown must be observed promptly even though the noise is still
        // running: the stop flag is checked every loop iteration.
        handle.shutdown().expect("clean shutdown under churn");

        stop_noise.store(true, std::sync::atomic::Ordering::Relaxed);
        noise_thread.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn debounce_buffer_waits_deduplicates_and_sorts() {
        let start = Instant::now();
        let mut buffer = DebounceBuffer::new(
            Duration::from_secs(2),
            whole_tree_rescan(std::path::Path::new("/tmp/devmap-debounce-fixture")),
        );
        buffer.push(["z.py", "a.py", "z.py"], start);

        assert!(buffer
            .take_ready(start + Duration::from_millis(1_999))
            .is_none());
        assert_eq!(
            buffer
                .take_ready(start + Duration::from_secs(2))
                .unwrap()
                .paths,
            ["a.py", "z.py"]
        );
        assert!(buffer.take_ready(start + Duration::from_secs(10)).is_none());
    }

    /// A continuously churning tree never goes quiet for `debounce`, so a
    /// flush that only fires on silence starved forever: build systems and
    /// autosave loops kept resetting `last_event` and the buffered paths were
    /// never delivered. The hold cap forces delivery once the oldest pending
    /// path has waited long enough — and resets cleanly afterwards.
    #[test]
    fn a_batch_held_past_the_cap_flushes_even_without_quiet() {
        let start = Instant::now();
        let mut buffer = DebounceBuffer::new(
            Duration::from_secs(2),
            whole_tree_rescan(std::path::Path::new("/tmp/devmap-debounce-fixture")),
        );

        // Events arriving continuously: every one inside the quiet window.
        buffer.push(["a.py"], start);
        for step in 1..=6 {
            buffer.push(
                [format!("a{step}.py")],
                start + Duration::from_millis(500 * step),
            );
            assert!(
                buffer
                    .take_ready(start + Duration::from_millis(500 * step))
                    .is_none(),
                "batch must stay debounced while events keep arriving"
            );
        }

        // Past MAX_DEBOUNCE_HOLD from the first push, the batch flushes even
        // though events never stopped.
        let flushed = buffer.take_ready(start + MAX_DEBOUNCE_HOLD).unwrap().paths;
        assert!(flushed.contains(&"a.py".to_string()));
        assert_eq!(flushed.len(), 7);
        assert!(
            flushed.iter().any(|path| path == "a6.py"),
            "paths pushed after the cap elapsed but before the flush must not be dropped"
        );

        // After a cap flush the state is reset: nothing more until new work.
        assert!(buffer.take_ready(start + MAX_DEBOUNCE_HOLD).is_none());
    }

    #[test]
    fn watcher_handle_has_explicit_shutdown() {
        let root = std::env::temp_dir().join(format!(
            "devmap-watcher-handle-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let handle = start_file_watcher(&root, |_| {}).unwrap();
        handle.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn test_s12_ignore_cache_reuses_rules_and_invalidates_on_rule_change() {
        let root = std::env::temp_dir().join(format!(
            "devmap-ignore-cache-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
        let ignored = root.join("ignored.py");
        std::fs::write(&ignored, "def ignored(): pass\n").unwrap();

        let mut cache = IgnoreVerdictCache::default();
        assert_eq!(cache.check(&root, &ignored, false).unwrap(), Some(true));
        assert_eq!(cache.check(&root, &ignored, false).unwrap(), Some(true));
        assert_eq!(cache.rebuild_count(), 1, "unchanged rules must be reused");

        let ignore_path = root.join(".gitignore");
        std::fs::write(&ignore_path, "another.py\n").unwrap();
        assert!(cache.observe_rule_event(&ignore_path));
        assert_eq!(cache.check(&root, &ignored, false).unwrap(), Some(false));
        assert_eq!(
            cache.rebuild_count(),
            2,
            "rule events must invalidate the cached verdict"
        );

        std::fs::remove_dir_all(root).unwrap();
    }

    /// The audit's `.ignore` flap, at the watcher: `.ignore` lists `x.ts`, so
    /// an event creating `x.ts` is not enqueued — the cold walk excludes it,
    /// and admitting it here is what put it in the graph after every drain and
    /// out again after every build.
    #[test]
    fn an_ignore_file_excludes_a_path_from_the_watcher_as_from_the_walk() {
        let root = scratch_root("dot-ignore");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".ignore"), "x.ts\n").unwrap();
        std::fs::write(root.join("x.ts"), "export const x = 1;\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();
        let created = notify::Event::new(EventKind::Create(notify::event::CreateKind::File))
            .add_path(root.join("x.ts"));
        assert!(
            watch_event_paths(&root, created, &mut cache).is_empty(),
            "a path `.ignore` names must not be enqueued"
        );
        let (walked, _) = devmap_extract::collect_sources_with_report(&root).unwrap();
        assert!(
            walked.iter().all(|(path, _)| path != "x.ts"),
            "precondition: the cold walk excludes it too: {walked:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A directory reported as modified is not a change to anything in it.
    #[test]
    fn a_directory_reported_modified_is_not_a_change_to_its_contents() {
        use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
        for kind in [
            EventKind::Modify(ModifyKind::Any),
            EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::WriteTime)),
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Any)),
        ] {
            assert!(is_directory_self_modify(&kind, true), "{kind:?}");
            assert!(!is_directory_self_modify(&kind, false), "a file: {kind:?}");
        }
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Remove(RemoveKind::Folder),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        ] {
            assert!(
                !is_directory_self_modify(&kind, true),
                "a directory that appeared, vanished or moved is still a change: {kind:?}"
            );
        }
    }

    /// The Windows report of a directory modified because a child was written
    /// reaches nothing, while the child's own event still does.
    #[cfg(windows)]
    #[test]
    fn on_windows_a_modified_parent_directory_is_not_enqueued() {
        let root = scratch_root("parent-modified");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/y.ts"), "export const y = 1;\n").unwrap();
        let mut cache = IgnoreVerdictCache::default();
        let parent =
            notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("src"));
        assert!(watch_event_paths(&root, parent, &mut cache).is_empty());
        let child =
            notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(root.join("src/y.ts"));
        assert_eq!(watch_event_paths(&root, child, &mut cache).queue.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Editing `.ignore` invalidates the cached verdict and re-evaluates it.
    ///
    /// `observe_rule_event` cleared the cache only for `.gitignore` and
    /// `info/exclude`, so an edit to `.ignore` never re-evaluated anything.
    #[test]
    fn editing_an_ignore_file_re_evaluates_the_cached_verdict() {
        let root = scratch_root("dot-ignore-edit");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let rules = root.join(".ignore");
        std::fs::write(&rules, "x.ts\n").unwrap();
        let candidate = root.join("x.ts");
        std::fs::write(&candidate, "export const x = 1;\n").unwrap();

        let mut cache = IgnoreVerdictCache::default();
        assert_eq!(cache.check(&root, &candidate, false).unwrap(), Some(true));
        assert_eq!(cache.check(&root, &candidate, false).unwrap(), Some(true));
        assert_eq!(cache.rebuild_count(), 1, "unchanged rules are reused");

        std::fs::write(&rules, "other.ts\n").unwrap();
        let edit = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(rules.clone());
        assert_eq!(
            watch_event_paths(&root, edit, &mut cache),
            whole_tree_rescan(&root),
            "a rule edit can expose files without touching them, so it rescans"
        );
        assert_eq!(
            cache.check(&root, &candidate, false).unwrap(),
            Some(false),
            "the edited rules no longer exclude x.ts"
        );
        assert_eq!(
            cache.rebuild_count(),
            2,
            "the `.ignore` event must have invalidated the cached verdict"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Ignore-rule stamps must reflect the rule files on disk.
    ///
    /// `rule_stamps` was replaceable with `Ok(vec![])` and `stamp_rule`'s
    /// file/NotFound guards were both mutable, undetected. The stamps are the
    /// entire cache-invalidation signal: constant-empty stamps compare equal
    /// forever, so an edited `.gitignore` never invalidates a cached verdict
    /// and the watcher keeps applying rules the user has already changed.
    #[test]
    fn ignore_rule_stamps_track_the_rules_on_disk() {
        let root = std::env::temp_dir().join(format!(
            "devmap-stamps-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let rules = root.join(".gitignore");
        std::fs::write(&rules, "build/\n").unwrap();
        // Stamps name canonical paths; macOS `temp_dir()` is a symlink.
        let stamped_rules = root.canonicalize().unwrap().join(".gitignore");
        let probe = root.join("src.py");
        std::fs::write(&probe, "x\n").unwrap();

        let before = IgnoreVerdictCache::rule_stamps(&root, &probe, false).unwrap();
        assert!(
            !before.is_empty(),
            "an existing .gitignore must produce a stamp; empty stamps can never \
             invalidate a cached verdict"
        );
        assert!(
            before.iter().any(|stamp| stamp.len.is_some()),
            "a real rule file must stamp its length, not read as absent: {before:?}"
        );

        // Editing the rules must change the stamp, or the cache is stuck.
        std::thread::sleep(Duration::from_millis(10));
        std::fs::write(&rules, "build/\ndist/\nmore/\n").unwrap();
        let after = IgnoreVerdictCache::rule_stamps(&root, &probe, false).unwrap();
        assert_ne!(
            before, after,
            "editing a rule file must change its stamp so the cached verdict is rebuilt"
        );

        // A missing rule file stamps as absent rather than erroring, so the
        // walk can still proceed.
        std::fs::remove_file(&rules).unwrap();
        let removed = IgnoreVerdictCache::rule_stamps(&root, &probe, false).unwrap();
        // The deleted file's own stamp: the others include whatever rule files
        // this machine really has, such as its global excludes file.
        assert!(
            removed
                .iter()
                .filter(|stamp| stamp.path == stamped_rules)
                .all(|stamp| stamp.len.is_none())
                && removed.iter().any(|stamp| stamp.path == stamped_rules),
            "a deleted rule file must stamp as absent: {removed:?}"
        );
        assert_ne!(
            after, removed,
            "deleting a rule file must invalidate the cache"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn watcher_never_reports_its_own_database_files() {
        let root = std::env::temp_dir().join(format!(
            "devmap-watcher-filter-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join(".devcouncil/codeintel")).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
        let (tx, rx) = mpsc::channel();
        let handle = start_file_watcher(&root, move |paths| tx.send(paths).unwrap()).unwrap();

        // Write once per round, then stay QUIET long enough for the debounce to
        // settle.
        //
        // Two failure modes have to be avoided at once, and they pull in
        // opposite directions. `start_file_watcher` returning does not
        // guarantee the platform watch is registered, so a single write up
        // front can land in that gap and be missed outright — the observed
        // failure was an empty result set, not a slow one, and no amount of
        // waiting recovers an event that was never delivered. But the watcher
        // only emits after `DEBOUNCE_SETTLE` of silence, so a loop that keeps
        // rewriting to compensate resets `last_event` on every pass and the
        // buffer never flushes: continuous retries starve the very callback
        // they are trying to trigger. Hence write, then wait out more than the
        // debounce before writing again. All three files are rewritten together
        // so the ignore assertions below stay under test on every round.
        const DEBOUNCE_SETTLE: Duration = Duration::from_secs(2);
        let quiet_window = DEBOUNCE_SETTLE * 3;
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut observed = Vec::new();
        let mut round = 0;
        let saw_main = |observed: &Vec<String>| {
            observed
                .iter()
                .any(|path: &String| path.ends_with("main.py"))
        };

        while Instant::now() < deadline && !saw_main(&observed) {
            round += 1;
            std::fs::write(
                root.join("main.py"),
                format!("def changed{round}(): pass\n"),
            )
            .unwrap();
            std::fs::write(
                root.join("ignored.py"),
                format!("def ignored{round}(): pass\n"),
            )
            .unwrap();
            std::fs::write(
                root.join(".devcouncil/codeintel/index.sqlite-wal"),
                format!("noise{round}").as_bytes(),
            )
            .unwrap();

            let quiet_until = Instant::now() + quiet_window;
            while Instant::now() < quiet_until && !saw_main(&observed) {
                if let Ok(paths) = rx.recv_timeout(Duration::from_millis(250)) {
                    observed.extend(paths);
                }
            }
        }
        handle.shutdown().unwrap();
        assert!(
            observed.iter().any(|path| path.ends_with("main.py")),
            "source change was not observed: {observed:?}"
        );
        assert!(
            observed.iter().all(|path| {
                !devmap_extract::paths::STATE_DIR_NAMES
                    .iter()
                    .any(|dir| path.contains(dir))
            }),
            "internal database change escaped watcher filter: {observed:?}"
        );
        assert!(
            observed.iter().all(|path| !path.ends_with("ignored.py")),
            "gitignored source escaped watcher filter: {observed:?}"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    /// K-B2: the debounce buffer must be bounded, and bounded by collapsing
    /// rather than dropping.
    ///
    /// `pending` was an uncapped `BTreeSet<String>` held for up to
    /// `MAX_DEBOUNCE_HOLD` (10 s). A `git checkout` across a large tree grows it
    /// with every changed path for that whole window, bounded only by how fast
    /// the tree changes — the watcher's memory is then a function of the user's
    /// git history, which is not a bound at all.
    ///
    /// What makes the cap safe is that it collapses to the root entry the drain
    /// already expands into a whole-tree rescan. That covers every path the
    /// buffer was holding *and* anything it had not been told about yet, so the
    /// only thing lost is the itemisation. Discarding paths instead would drop
    /// real edits with nothing recording the loss.
    #[test]
    fn a_flood_of_paths_collapses_to_a_rescan_instead_of_growing() {
        let root = std::path::Path::new("/tmp/devmap-debounce-flood");
        let sentinel = whole_tree_rescan(root);
        let start = Instant::now();
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), sentinel.clone());

        for index in 0..(MAX_DEBOUNCE_PATHS + 500) {
            buffer.push([format!("src/file_{index}.py")], start);
        }

        let ready = buffer
            .take_ready(start + Duration::from_secs(3))
            .expect("a matured batch must flush")
            .paths;
        assert!(
            ready.len() <= MAX_DEBOUNCE_PATHS,
            "the buffer held {} paths; the cap is {MAX_DEBOUNCE_PATHS}, and an \
             unbounded set here is bounded only by how fast the tree changes",
            ready.len()
        );
        assert_eq!(
            ready, sentinel,
            "past the cap the buffer must carry the whole-tree rescan entry, which \
             covers every path it was holding plus whatever it had not yet seen. \
             Anything else here is a dropped edit."
        );
    }

    /// The OFF direction: an ordinary batch is still itemised.
    ///
    /// A buffer that answered "rescan the world" to every batch would satisfy
    /// the test above while making every single-file edit re-walk the tree.
    #[test]
    fn an_ordinary_batch_is_not_collapsed() {
        let root = std::path::Path::new("/tmp/devmap-debounce-ordinary");
        let start = Instant::now();
        let mut buffer = DebounceBuffer::new(Duration::from_secs(2), whole_tree_rescan(root));
        buffer.push(["src/a.py", "src/b.py"], start);

        let ready = buffer
            .take_ready(start + Duration::from_secs(3))
            .expect("a matured batch must flush")
            .paths;
        assert_eq!(
            ready,
            vec!["src/a.py".to_string(), "src/b.py".to_string()],
            "two edits are two edits, not a reason to re-index everything"
        );
    }
}

#[cfg(test)]
mod git_head_tests {
    use super::*;

    fn is_git_ref_event(root: &Path, path: &Path) -> bool {
        super::is_git_ref_event(root, path).expect("fixture metadata is readable")
    }

    fn root() -> std::path::PathBuf {
        std::path::PathBuf::from("/repo")
    }

    /// A moved checkout is visible to the watcher. (B5)
    ///
    /// `.git/` is pruned by `is_ignored_path`, which is right for indexing and
    /// wrong for noticing: a commit, branch switch, rebase or stash changes
    /// what the index should contain while touching no watched file, so before
    /// this the daemon never woke at all.
    #[test]
    fn git_ref_movement_is_observed() {
        for path in [
            ".git/HEAD",
            ".git/packed-refs",
            ".git/refs/heads/main",
            ".git/refs/remotes/origin/main",
            ".git/refs/tags/v1.0.0",
        ] {
            assert!(
                is_git_ref_event(&root(), &root().join(path)),
                "{path} defines which commit is checked out and must be observed"
            );
        }
    }

    /// The observation is narrow on purpose.
    ///
    /// `.git/` churns constantly — object writes, index updates, lock files.
    /// Admitting it wholesale would wake the daemon on every `git status`, and
    /// a watcher that fires continuously is one an operator turns off.
    #[test]
    fn ordinary_git_churn_is_not_observed() {
        for (path, why) in [
            (
                ".git/index",
                "changes on `git add` with no working-tree change",
            ),
            (".git/objects/ab/cdef", "object writes are not ref movement"),
            (".git/COMMIT_EDITMSG", "an editor buffer, not a ref"),
            (".git/logs/HEAD", "the reflog trails the ref it records"),
            (".git/config", "configuration is not a checkout"),
        ] {
            assert!(
                !is_git_ref_event(&root(), &root().join(path)),
                "{path} must not wake the daemon: {why}"
            );
        }
    }

    /// Git's write-in-progress files must not double-wake.
    ///
    /// Every ref update writes `X.lock` then renames it onto `X`. Admitting
    /// both means two resyncs per commit, the first against a half-written ref.
    #[test]
    fn lock_files_are_not_observed() {
        for path in [".git/HEAD.lock", ".git/refs/heads/main.lock"] {
            assert!(
                !is_git_ref_event(&root(), &root().join(path)),
                "{path} is git's write-in-progress file; the real file follows"
            );
        }
    }

    /// A path outside the watched root is never a ref event, whatever it looks
    /// like. A nested checkout's `.git` is not this repository's.
    #[test]
    fn a_foreign_git_directory_is_not_observed() {
        assert!(!is_git_ref_event(
            &root(),
            std::path::Path::new("/elsewhere/.git/HEAD")
        ));
    }

    /// On Unix `\` is a byte of a name, not a separator, and git refuses it in
    /// a ref name, so `.git/refs\heads\main` is a stray file, not a ref. The
    /// fold made it read as `refs/heads/main` and woke the daemon for it.
    #[cfg(unix)]
    #[test]
    fn a_backslash_name_under_the_git_dir_is_not_a_ref_on_unix() {
        for path in [".git/refs\\heads\\main", ".git/refs\\tags\\v1"] {
            assert!(
                !is_git_ref_event(&root(), &root().join(path)),
                "{path} is one file name on Unix, not a ref"
            );
        }
        assert!(is_git_ref_event(
            &root(),
            &root().join(".git/refs/heads/main")
        ));
    }

    /// Ordinary source files are unaffected by the carve-out.
    #[test]
    fn source_paths_are_not_mistaken_for_ref_events() {
        for path in ["src/main.rs", "docs/.gitignore", "vendor/git/HEAD.rs"] {
            assert!(!is_git_ref_event(&root(), &root().join(path)), "{path}");
        }
    }

    /// A broken `.git` pointer at the repository root must not refuse watcher
    /// startup or collapse ignored-file events into whole-tree rescans.
    #[test]
    fn broken_root_git_pointer_starts_watcher_and_honors_ignore_verdicts() {
        let root = std::env::temp_dir().join(format!(
            "devmap-broken-root-git-ptr-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(root.join(".git"), "gitdir: /nonexistent/devmap/gitdir\n").unwrap();
        std::fs::write(root.join(".gitignore"), "dropped.ts\n").unwrap();
        std::fs::write(root.join("dropped.ts"), "export const v = 1;\n").unwrap();
        std::fs::write(root.join("kept.ts"), "export const v = 1;\n").unwrap();

        assert!(
            !is_git_ref_event(&root, &root.join("dropped.ts")),
            "broken root .git pointer must not fail is_git_ref_event"
        );

        let mut cache = IgnoreVerdictCache::default();
        let dropped_event = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("dropped.ts"));
        assert!(
            watch_event_paths(&root, dropped_event, &mut cache).is_empty(),
            "ignored path under broken root .git pointer must stay filtered, not trigger rescan"
        );

        let kept_event = notify::Event::new(EventKind::Modify(notify::event::ModifyKind::Any))
            .add_path(root.join("kept.ts"));
        assert_eq!(
            watch_event_paths(&root, kept_event, &mut cache),
            vec![root.join("kept.ts").to_string_lossy().into_owned()],
            "non-ignored path under broken root .git pointer must be admitted"
        );

        let handle = start_file_watcher(&root, |_| {})
            .expect("watcher startup must tolerate broken root .git pointer");
        handle.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn degraded_os_watcher_fallback_delivers_edits_deletes_and_rule_changes_without_os_events() {
        let root = std::env::temp_dir().join(format!(
            "devmap-fallback-degraded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(
            root.join(".git/refs/heads/main"),
            "1111111111111111111111111111111111111111\n",
        )
        .unwrap();
        std::fs::write(root.join(".gitignore"), "ignored.py\n").unwrap();
        std::fs::write(root.join("main.py"), "def v1(): pass\n").unwrap();
        std::fs::write(root.join("gone.py"), "def gone(): pass\n").unwrap();
        std::fs::write(root.join("extra.py"), "def extra(): pass\n").unwrap();
        let root = root.canonicalize().unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let handle = start_file_watcher_with_test_mode(
            &root,
            move |paths| {
                let _ = tx.send(paths);
            },
            Duration::from_millis(150),
            true,
            true,
        )
        .unwrap();

        let drain_until = |pred: &dyn Fn(&[String]) -> bool, label: &str| {
            let deadline = Instant::now() + Duration::from_secs(4);
            let mut seen = Vec::new();
            while Instant::now() < deadline {
                if let Ok(batch) = rx.recv_timeout(Duration::from_millis(100)) {
                    seen.extend(batch);
                    if pred(&seen) {
                        return seen;
                    }
                }
            }
            panic!("timed out waiting for fallback batch ({label}); seen={seen:?}");
        };

        // 1. Ignored write must stay filtered; real edit must be delivered.
        std::fs::write(root.join("ignored.py"), "def ign(): pass\n").unwrap();
        std::fs::write(root.join("main.py"), "def v2(): pass\n").unwrap();
        let batch1 = drain_until(
            &|paths| paths.iter().any(|p| p.ends_with("main.py")),
            "edit main.py",
        );
        assert!(
            batch1.iter().all(|p| !p.ends_with("ignored.py")),
            "ignored.py escaped fallback filter: {batch1:?}"
        );

        // 2. File deletion must be delivered.
        std::fs::remove_file(root.join("gone.py")).unwrap();
        drain_until(
            &|paths| paths.iter().any(|p| p.ends_with("gone.py")),
            "delete gone.py",
        );

        // 3. `.ignore` creation/update must request a whole-tree rescan.
        std::fs::write(root.join(".ignore"), "extra.py\n").unwrap();
        let root_str = root.to_string_lossy().into_owned();
        drain_until(
            &|paths| paths.iter().any(|p| p == &root_str),
            ".ignore rescan",
        );

        // 4. Git ref move must emit GIT_HEAD_SENTINEL.
        std::fs::write(
            root.join(".git/refs/heads/main"),
            "2222222222222222222222222222222222222222\n",
        )
        .unwrap();
        drain_until(
            &|paths| paths.iter().any(|p| p == GIT_HEAD_SENTINEL),
            "git ref move",
        );

        handle.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod watcher_mode_and_budget_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let id = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "devmap-watch-mode-{label}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn watch_mode_from_str_parses_valid_and_rejects_invalid() {
        assert_eq!("auto".parse::<WatchMode>().unwrap(), WatchMode::Auto);
        assert_eq!("NATIVE".parse::<WatchMode>().unwrap(), WatchMode::Native);
        assert_eq!("  poll ".parse::<WatchMode>().unwrap(), WatchMode::Poll);
        assert!("bogus".parse::<WatchMode>().is_err());
        assert!("".parse::<WatchMode>().is_err());
    }

    #[test]
    fn compute_linux_default_watch_budget_scales_with_inotify_limit() {
        assert_eq!(
            compute_linux_default_watch_budget(&WatchLimits {
                max_user_watches: Some(0),
                ..Default::default()
            }),
            0
        );
        assert_eq!(
            compute_linux_default_watch_budget(&WatchLimits {
                max_user_watches: Some(8_192),
                ..Default::default()
            }),
            2_048
        );
        assert_eq!(
            compute_linux_default_watch_budget(&WatchLimits {
                max_user_watches: Some(65_536),
                ..Default::default()
            }),
            16_384
        );
        assert_eq!(
            compute_linux_default_watch_budget(&WatchLimits {
                max_user_watches: Some(524_288),
                ..Default::default()
            }),
            DEFAULT_LINUX_WATCH_BUDGET_CAP
        );
        assert_eq!(
            compute_linux_default_watch_budget(&WatchLimits::default()),
            DEFAULT_LINUX_WATCH_BUDGET_FALLBACK
        );
    }

    #[test]
    fn is_watch_limit_error_matches_enospc_and_emfile() {
        assert!(is_watch_limit_error(&notify::Error::new(
            notify::ErrorKind::MaxFilesWatch
        )));
        assert!(is_watch_limit_error(&notify::Error::io(
            std::io::Error::from_raw_os_error(24)
        )));
        assert!(is_watch_limit_error(&notify::Error::io(
            std::io::Error::from_raw_os_error(28)
        )));
        assert!(!is_watch_limit_error(&notify::Error::io(
            std::io::Error::from_raw_os_error(2)
        )));
    }

    #[test]
    fn poll_mode_detects_edits_without_native_watcher_and_reports_health() {
        let root = make_temp_dir("poll-mode");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/app.py"), "def v1():\n    return 1\n").unwrap();

        let (tx, rx) = channel();
        let health = Arc::new(WatcherHealthState::default());
        let handle = start_file_watcher_inner(
            &root,
            move |paths| {
                let _ = tx.send(paths);
            },
            WatchBacklog::default(),
            Duration::from_millis(50),
            false,
            false,
            |_| false,
            WatchConfig {
                mode: WatchMode::Poll,
                max_watch_dirs: Some(42),
            },
            Arc::clone(&health),
        )
        .expect("poll mode should start without OS watcher");

        // Poll mode must not instantiate a RecommendedWatcher.
        assert!(crate::lock_recover(&handle.watcher).is_none());
        let snap = handle.health();
        assert_eq!(snap.mode, "poll");
        assert_eq!(snap.watched_dirs, 0);
        assert_eq!(snap.max_watch_dirs, Some(42));
        assert!(snap
            .degraded_reason
            .as_deref()
            .is_some_and(|r| r.contains("poll")));

        std::fs::write(root.join("src/app.py"), "def v2():\n    return 2\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_edit = false;
        while Instant::now() < deadline {
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(100)) {
                if batch.iter().any(|p| p.ends_with("app.py")) {
                    saw_edit = true;
                    break;
                }
            }
        }
        assert!(saw_edit, "poll mode did not deliver edit to src/app.py");

        handle.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_pruned_registration_skips_ignored_dirs_and_git_objects() {
        let root = make_temp_dir("linux-pruned");
        std::fs::create_dir_all(root.join("src/pkg")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/leftpad/nested")).unwrap();
        std::fs::create_dir_all(root.join("target/debug/deps")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects/ab")).unwrap();
        std::fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(root.join("src/pkg/mod.rs"), "pub fn a() {}\n").unwrap();

        let policy = PathPolicy::for_root(&root);
        let (desired, _ref_roots) =
            LinuxWatchTracker::collect_all_desired(&root, &policy, None).unwrap();

        assert!(desired.contains(&root));
        assert!(desired.contains(&root.join("src")));
        assert!(desired.contains(&root.join("src/pkg")));
        assert!(desired.contains(&root.join(".git")));
        assert!(desired.contains(&root.join(".git/refs")));
        assert!(desired.contains(&root.join(".git/refs/heads")));
        assert!(desired.contains(&root.join(".git/info")));

        assert!(!desired.contains(&root.join("node_modules")));
        assert!(!desired.contains(&root.join("node_modules/leftpad")));
        assert!(!desired.contains(&root.join("target")));
        assert!(!desired.contains(&root.join("target/debug")));
        assert!(!desired.contains(&root.join(".git/objects")));
        assert!(!desired.contains(&root.join(".git/objects/ab")));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_budget_exceeded_falls_back_in_auto_and_fails_in_native() {
        let root = make_temp_dir("linux-budget");
        for i in 0..5 {
            std::fs::create_dir_all(root.join(format!("dir_{i}"))).unwrap();
        }
        std::fs::write(root.join("dir_0/a.py"), "x = 1\n").unwrap();

        // Strict native mode must fail fast when explicit budget is exceeded.
        let native_err = start_file_watcher_inner(
            &root,
            |_| {},
            WatchBacklog::default(),
            Duration::from_millis(50),
            false,
            false,
            |_| false,
            WatchConfig {
                mode: WatchMode::Native,
                max_watch_dirs: Some(2),
            },
            Arc::new(WatcherHealthState::default()),
        );
        assert!(
            native_err.is_err(),
            "native mode should fail when explicit budget is exceeded"
        );

        // Auto mode must switch cleanly to polling and detect edits.
        let (tx, rx) = channel();
        let health = Arc::new(WatcherHealthState::default());
        let handle = start_file_watcher_inner(
            &root,
            move |paths| {
                let _ = tx.send(paths);
            },
            WatchBacklog::default(),
            Duration::from_millis(50),
            false,
            false,
            |_| false,
            WatchConfig {
                mode: WatchMode::Auto,
                max_watch_dirs: Some(2),
            },
            Arc::clone(&health),
        )
        .expect("auto mode should fall back to polling on budget overflow");

        let snap = handle.health();
        assert_eq!(snap.mode, "poll");
        assert_eq!(snap.watched_dirs, 0);
        assert_eq!(snap.max_watch_dirs, Some(2));
        assert!(snap
            .degraded_reason
            .as_deref()
            .is_some_and(|r| r.contains("budget exceeded")));
        assert!(crate::lock_recover(&handle.watcher).is_none());

        std::fs::write(root.join("dir_0/a.py"), "x = 2\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_edit = false;
        while Instant::now() < deadline {
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(100)) {
                if batch.iter().any(|p| p.ends_with("a.py")) {
                    saw_edit = true;
                    break;
                }
            }
        }
        assert!(saw_edit, "polling fallback did not detect edit");

        handle.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_dynamic_dir_creation_tracks_count_and_falls_back_on_budget_overflow() {
        let root = make_temp_dir("linux-dynamic-budget");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.py"), "x = 1\n").unwrap();

        let (tx, rx) = channel();
        let health = Arc::new(WatcherHealthState::default());
        // Initial dirs: root + src = 2; cap = 3 allows 1 dynamic dir, 2nd triggers fallback.
        let handle = start_file_watcher_inner(
            &root,
            move |paths| {
                let _ = tx.send(paths);
            },
            WatchBacklog::default(),
            Duration::from_millis(50),
            false,
            false,
            |_| false,
            WatchConfig {
                mode: WatchMode::Auto,
                max_watch_dirs: Some(3),
            },
            Arc::clone(&health),
        )
        .expect("watcher should start within budget");

        let snap0 = handle.health();
        assert_eq!(snap0.mode, "native");
        assert_eq!(snap0.watched_dirs, 2);
        assert_eq!(snap0.max_watch_dirs, Some(3));
        assert!(snap0.degraded_reason.is_none());

        // Create 1st dynamic directory -> watched_dirs becomes 3 (still native).
        std::fs::create_dir_all(root.join("src/sub1")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && handle.health().watched_dirs < 3 {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(handle.health().mode, "native");
        assert_eq!(handle.health().watched_dirs, 3);

        // Create 2nd dynamic directory -> exceeds cap of 3 -> switches to poll mode.
        std::fs::create_dir_all(root.join("src/sub2")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && handle.health().mode != "poll" {
            std::thread::sleep(Duration::from_millis(25));
        }
        let snap2 = handle.health();
        assert_eq!(snap2.mode, "poll");
        assert_eq!(snap2.watched_dirs, 0);
        assert!(snap2
            .degraded_reason
            .as_deref()
            .is_some_and(|r| r.contains("budget exceeded")));

        // Verify edits inside sub2 are still detected in polling mode.
        std::fs::write(root.join("src/sub2/b.py"), "y = 1\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        let mut saw_sub2 = false;
        while Instant::now() < deadline {
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(100)) {
                if batch
                    .iter()
                    .any(|p| p.ends_with("b.py") || p == &root.to_string_lossy())
                {
                    saw_sub2 = true;
                    break;
                }
            }
        }
        assert!(saw_sub2, "fallback polling did not detect write in sub2");

        handle.shutdown().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}
