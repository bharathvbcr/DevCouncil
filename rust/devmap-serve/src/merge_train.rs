//! Bounded in-memory merge-train state hub and subscriber fan-out for `devmap-serve`.
//!
//! Streaming subscribers hold permits from a dedicated [`Admission`] pool
//! (`MAX_MERGE_TRAIN_SUBSCRIBERS`) completely separate from the IPC server's
//! request-response `MAX_CONCURRENT_CONNECTIONS` pool, and each subscriber owns
//! a bounded `mpsc` queue (`DEFAULT_SUBSCRIBER_QUEUE_CAPACITY`). When a slow
//! consumer's queue fills, it is evicted immediately with an explicit
//! `resync_required` signal rather than growing daemon memory without bound.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use devmap_query::contract::{
    MergeTrainActionKind, MergeTrainActionRequest, MergeTrainActionResponse, MergeTrainBatch,
    MergeTrainBatchStage, MergeTrainBisection, MergeTrainCollision, MergeTrainEvent,
    MergeTrainEventKind, MergeTrainItemStatus, MergeTrainQueueItem, MergeTrainSnapshot,
    MERGE_TRAIN_CONTRACT_VERSION,
};
use tokio::sync::{mpsc, Notify};

use crate::admission::{Admission, Admitted};

/// Dedicated connection ceiling for long-lived `merge_train_subscribe` streams,
/// isolated from the `MAX_CONCURRENT_CONNECTIONS` (64) request-response pool.
pub const MAX_MERGE_TRAIN_SUBSCRIBERS: usize = 32;

/// Default bounded per-subscriber event queue depth before a slow consumer is
/// evicted with a `resync_required` error.
pub const DEFAULT_SUBSCRIBER_QUEUE_CAPACITY: usize = 64;

/// Maximum time a subscriber write may stall before the peer is treated as
/// wedged and disconnected.
pub const SUBSCRIBER_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Periodic keepalive notification interval used to detect silently dead peers
/// that half-closed their write side or vanished without a TCP/Unix RST.
pub const SUBSCRIBER_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// Maximum length of a merge-train target or batch identifier accepted over IPC.
pub const MAX_MERGE_TRAIN_ID_BYTES: usize = 256;

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Shared overflow latch between [`MergeTrainHub`] and one subscriber task.
pub struct SubscriberOverflow {
    tripped: AtomicBool,
    missed_events: AtomicU64,
    latest_sequence: AtomicU64,
    notify: Notify,
}

impl SubscriberOverflow {
    fn new() -> Self {
        Self {
            tripped: AtomicBool::new(false),
            missed_events: AtomicU64::new(0),
            latest_sequence: AtomicU64::new(0),
            notify: Notify::new(),
        }
    }

    fn record_drop(&self, latest_sequence: u64) {
        self.missed_events.fetch_add(1, Ordering::Relaxed);
        self.latest_sequence
            .fetch_max(latest_sequence, Ordering::Relaxed);
        if !self.tripped.swap(true, Ordering::SeqCst) {
            self.notify.notify_one();
        }
    }

    pub fn is_tripped(&self) -> bool {
        self.tripped.load(Ordering::SeqCst)
    }

    pub async fn notified(&self) {
        if self.is_tripped() {
            return;
        }
        self.notify.notified().await;
    }

    pub fn details(&self) -> (u64, u64) {
        (
            self.missed_events.load(Ordering::Relaxed).max(1),
            self.latest_sequence.load(Ordering::Relaxed),
        )
    }
}

struct SubscriberSlot {
    tx: mpsc::Sender<MergeTrainEvent>,
    overflow: Arc<SubscriberOverflow>,
}

struct HubInner {
    next_subscriber_id: u64,
    snapshot: MergeTrainSnapshot,
    subscribers: HashMap<u64, SubscriberSlot>,
}

impl HubInner {
    fn new() -> Self {
        Self {
            next_subscriber_id: 1,
            snapshot: MergeTrainSnapshot {
                contract_version: MERGE_TRAIN_CONTRACT_VERSION,
                sequence: 0,
                repo_id: None,
                repo_root: String::new(),
                base_ref: None,
                updated_at_unix_ms: now_unix_ms(),
                queue: Vec::new(),
                batches: Vec::new(),
                collisions: Vec::new(),
                bisections: Vec::new(),
            },
            subscribers: HashMap::new(),
        }
    }

    fn emit(&mut self, kind: MergeTrainEventKind) -> MergeTrainEvent {
        self.snapshot.sequence = self.snapshot.sequence.saturating_add(1);
        let ts = now_unix_ms();
        self.snapshot.updated_at_unix_ms = ts;
        let event = MergeTrainEvent {
            contract_version: MERGE_TRAIN_CONTRACT_VERSION,
            sequence: self.snapshot.sequence,
            timestamp_unix_ms: ts,
            event: kind,
        };
        let latest_seq = self.snapshot.sequence;
        self.subscribers.retain(|_, slot| {
            match slot.tx.try_send(event.clone()) {
                Ok(()) => true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Slow consumer: trip overflow latch and evict from hub
                    // immediately so daemon memory remains strictly bounded.
                    slot.overflow.record_drop(latest_seq);
                    false
                }
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            }
        });
        event
    }
}

/// Live handle owned by one `merge_train_subscribe` stream task.
///
/// Dropping this handle removes the subscriber from [`MergeTrainHub`] and
/// returns its dedicated [`Admitted`] permit to the subscriber pool.
pub struct MergeTrainSubscription {
    id: u64,
    hub: Arc<MergeTrainHub>,
    pub rx: mpsc::Receiver<MergeTrainEvent>,
    pub overflow: Arc<SubscriberOverflow>,
    _permit: Admitted,
}

impl Drop for MergeTrainSubscription {
    fn drop(&mut self) {
        let mut inner = crate::lock_recover(&self.hub.inner);
        inner.subscribers.remove(&self.id);
    }
}

/// Thread-safe merge-train state store and bounded fan-out hub.
pub struct MergeTrainHub {
    inner: Mutex<HubInner>,
    subscriber_admission: Admission,
    queue_capacity: usize,
    heartbeat_interval: Duration,
}

impl Default for MergeTrainHub {
    fn default() -> Self {
        Self::new()
    }
}

impl MergeTrainHub {
    pub fn new() -> Self {
        Self::with_limits(
            MAX_MERGE_TRAIN_SUBSCRIBERS,
            DEFAULT_SUBSCRIBER_QUEUE_CAPACITY,
        )
    }

    /// Construct a hub with custom subscriber and per-subscriber queue limits
    /// (both clamped to at least 1).
    pub fn with_limits(max_subscribers: usize, queue_capacity: usize) -> Self {
        Self {
            inner: Mutex::new(HubInner::new()),
            subscriber_admission: Admission::new(max_subscribers.max(1)),
            queue_capacity: queue_capacity.max(1),
            heartbeat_interval: SUBSCRIBER_HEARTBEAT_INTERVAL,
        }
    }

    pub fn heartbeat_interval(&self) -> Duration {
        self.heartbeat_interval
    }

    /// Number of currently admitted subscriber streams.
    pub fn active_subscribers(&self) -> usize {
        self.subscriber_admission.in_flight()
    }

    /// Current monotonically increasing sequence number.
    pub fn current_sequence(&self) -> u64 {
        crate::lock_recover(&self.inner).snapshot.sequence
    }

    /// Stamp repository metadata onto the snapshot if not yet populated.
    pub fn set_repository_context(&self, repo_root: String, repo_id: Option<String>) {
        let mut inner = crate::lock_recover(&self.inner);
        inner.snapshot.repo_root = repo_root;
        if repo_id.is_some() {
            inner.snapshot.repo_id = repo_id;
        }
    }

    /// Atomically acquire a subscriber permit, capture the current full
    /// snapshot, and register a bounded per-subscriber event queue.
    ///
    /// Returns `None` if the dedicated subscriber pool is saturated.
    pub fn try_subscribe(
        self: &Arc<Self>,
        repo_root: Option<&Path>,
        repo_id: Option<String>,
    ) -> Option<(MergeTrainSnapshot, MergeTrainSubscription)> {
        let permit = self.subscriber_admission.try_admit()?;
        let (tx, rx) = mpsc::channel(self.queue_capacity);
        let overflow = Arc::new(SubscriberOverflow::new());

        let (id, snapshot) = {
            let mut inner = crate::lock_recover(&self.inner);
            if inner.snapshot.repo_root.is_empty() {
                if let Some(root) = repo_root {
                    inner.snapshot.repo_root = root.display().to_string();
                }
            }
            if inner.snapshot.repo_id.is_none() {
                inner.snapshot.repo_id = repo_id;
            }
            let id = inner.next_subscriber_id;
            inner.next_subscriber_id = inner.next_subscriber_id.saturating_add(1);
            inner.subscribers.insert(
                id,
                SubscriberSlot {
                    tx,
                    overflow: Arc::clone(&overflow),
                },
            );
            (id, inner.snapshot.clone())
        };

        Some((
            snapshot,
            MergeTrainSubscription {
                id,
                hub: Arc::clone(self),
                rx,
                overflow,
                _permit: permit,
            },
        ))
    }

    /// Upsert a batch and broadcast a `BatchUpdated` delta event.
    pub fn publish_batch(&self, batch: MergeTrainBatch) -> MergeTrainEvent {
        let mut inner = crate::lock_recover(&self.inner);
        if let Some(existing) = inner
            .snapshot
            .batches
            .iter_mut()
            .find(|b| b.batch_id == batch.batch_id)
        {
            *existing = batch.clone();
        } else {
            inner.snapshot.batches.push(batch.clone());
        }
        inner.emit(MergeTrainEventKind::BatchUpdated { batch })
    }

    /// Record a collision and broadcast a `CollisionDetected` delta event.
    pub fn publish_collision(&self, collision: MergeTrainCollision) -> MergeTrainEvent {
        let mut inner = crate::lock_recover(&self.inner);
        if let Some(existing) = inner
            .snapshot
            .collisions
            .iter_mut()
            .find(|c| c.collision_id == collision.collision_id)
        {
            *existing = collision.clone();
        } else {
            inner.snapshot.collisions.push(collision.clone());
        }
        inner.emit(MergeTrainEventKind::CollisionDetected { collision })
    }

    /// Remove a resolved collision and broadcast a `CollisionResolved` delta event.
    pub fn resolve_collision(&self, collision_id: impl Into<String>) -> MergeTrainEvent {
        let collision_id = collision_id.into();
        let mut inner = crate::lock_recover(&self.inner);
        inner
            .snapshot
            .collisions
            .retain(|c| c.collision_id != collision_id);
        inner.emit(MergeTrainEventKind::CollisionResolved { collision_id })
    }

    /// Upsert a bisection record and broadcast a `BisectionUpdated` delta event.
    pub fn publish_bisection(&self, bisection: MergeTrainBisection) -> MergeTrainEvent {
        let mut inner = crate::lock_recover(&self.inner);
        if let Some(existing) = inner
            .snapshot
            .bisections
            .iter_mut()
            .find(|b| b.bisection_id == bisection.bisection_id)
        {
            *existing = bisection.clone();
        } else {
            inner.snapshot.bisections.push(bisection.clone());
        }
        inner.emit(MergeTrainEventKind::BisectionUpdated { bisection })
    }

    /// Apply a validated operator action (`enqueue`, `dequeue`, `land`, `retry`),
    /// update the canonical snapshot, broadcast delta events to live subscribers,
    /// and return a structured [`MergeTrainActionResponse`].
    pub fn apply_action(
        &self,
        req: &MergeTrainActionRequest,
        verified_repo_id: &str,
        owner_root: &Path,
    ) -> Result<MergeTrainActionResponse, String> {
        let mut inner = crate::lock_recover(&self.inner);
        if inner.snapshot.repo_root.is_empty() {
            inner.snapshot.repo_root = owner_root.display().to_string();
        }
        inner.snapshot.repo_id = Some(verified_repo_id.to_owned());
        if let Some(base_ref) = &req.base_ref {
            inner.snapshot.base_ref = Some(base_ref.clone());
        }

        let ts = now_unix_ms();
        let target = req.target.trim().to_owned();

        let (batch_id, message) = match req.action {
            MergeTrainActionKind::Enqueue => {
                let item = if let Some(existing) =
                    inner.snapshot.queue.iter_mut().find(|i| i.target == target)
                {
                    existing.status = MergeTrainItemStatus::Queued;
                    if let Some(priority) = req.priority {
                        existing.priority = priority;
                    }
                    existing.batch_id = req.batch_id.clone().or_else(|| existing.batch_id.clone());
                    existing.updated_at_unix_ms = ts;
                    existing.clone()
                } else {
                    let item = MergeTrainQueueItem {
                        target: target.clone(),
                        branch: None,
                        head_sha: None,
                        status: MergeTrainItemStatus::Queued,
                        priority: req.priority.unwrap_or(0),
                        risk_score: None,
                        batch_id: req.batch_id.clone(),
                        enqueued_at_unix_ms: ts,
                        updated_at_unix_ms: ts,
                    };
                    inner.snapshot.queue.push(item.clone());
                    item
                };
                let bid = item.batch_id.clone();
                inner.emit(MergeTrainEventKind::QueueUpdated {
                    item,
                    removed: false,
                });
                (bid, Some(format!("enqueued {target}")))
            }
            MergeTrainActionKind::Dequeue => {
                let pos = inner
                    .snapshot
                    .queue
                    .iter()
                    .position(|i| i.target == target)
                    .ok_or_else(|| {
                        format!("target {target:?} is not currently in the merge train")
                    })?;
                let mut item = inner.snapshot.queue.remove(pos);
                item.status = MergeTrainItemStatus::Dequeued;
                item.updated_at_unix_ms = ts;
                let bid = item.batch_id.clone();
                inner.emit(MergeTrainEventKind::QueueUpdated {
                    item,
                    removed: true,
                });
                (bid, Some(format!("dequeued {target}")))
            }
            MergeTrainActionKind::Land => {
                let bid = req
                    .batch_id
                    .clone()
                    .unwrap_or_else(|| format!("batch-{target}"));
                let batch = if let Some(existing) = inner
                    .snapshot
                    .batches
                    .iter_mut()
                    .find(|b| b.batch_id == bid)
                {
                    existing.stage = MergeTrainBatchStage::Landing;
                    if !existing.targets.iter().any(|t| t == &target) {
                        existing.targets.push(target.clone());
                    }
                    existing.updated_at_unix_ms = ts;
                    existing.summary = req
                        .reason
                        .clone()
                        .or_else(|| Some(format!("landing {target}")));
                    existing.clone()
                } else {
                    let batch = MergeTrainBatch {
                        batch_id: bid.clone(),
                        stage: MergeTrainBatchStage::Landing,
                        targets: vec![target.clone()],
                        attempt: 1,
                        base_ref: req
                            .base_ref
                            .clone()
                            .or_else(|| inner.snapshot.base_ref.clone()),
                        head_sha: None,
                        started_at_unix_ms: ts,
                        updated_at_unix_ms: ts,
                        summary: req
                            .reason
                            .clone()
                            .or_else(|| Some(format!("landing {target}"))),
                    };
                    inner.snapshot.batches.push(batch.clone());
                    batch
                };
                if let Some(item) = inner.snapshot.queue.iter_mut().find(|i| i.target == target) {
                    item.status = MergeTrainItemStatus::Landing;
                    item.batch_id = Some(bid.clone());
                    item.updated_at_unix_ms = ts;
                }
                inner.emit(MergeTrainEventKind::BatchUpdated { batch });
                (Some(bid), Some(format!("landing {target}")))
            }
            MergeTrainActionKind::Retry => {
                let bid = req
                    .batch_id
                    .clone()
                    .unwrap_or_else(|| format!("batch-{target}"));
                let batch = if let Some(existing) = inner
                    .snapshot
                    .batches
                    .iter_mut()
                    .find(|b| b.batch_id == bid)
                {
                    existing.stage = MergeTrainBatchStage::Planning;
                    existing.attempt = existing.attempt.saturating_add(1);
                    existing.updated_at_unix_ms = ts;
                    existing.summary = req
                        .reason
                        .clone()
                        .or_else(|| Some(format!("retry attempt {}", existing.attempt)));
                    existing.clone()
                } else {
                    let batch = MergeTrainBatch {
                        batch_id: bid.clone(),
                        stage: MergeTrainBatchStage::Planning,
                        targets: vec![target.clone()],
                        attempt: 1,
                        base_ref: req
                            .base_ref
                            .clone()
                            .or_else(|| inner.snapshot.base_ref.clone()),
                        head_sha: None,
                        started_at_unix_ms: ts,
                        updated_at_unix_ms: ts,
                        summary: req
                            .reason
                            .clone()
                            .or_else(|| Some(format!("retrying {target}"))),
                    };
                    inner.snapshot.batches.push(batch.clone());
                    batch
                };
                if let Some(item) = inner.snapshot.queue.iter_mut().find(|i| i.target == target) {
                    item.status = MergeTrainItemStatus::Planning;
                    item.batch_id = Some(bid.clone());
                    item.updated_at_unix_ms = ts;
                }
                inner.emit(MergeTrainEventKind::BatchUpdated { batch });
                (Some(bid), Some(format!("retrying {target}")))
            }
        };

        let action_event = inner.emit(MergeTrainEventKind::ActionApplied {
            action: req.action,
            target: target.clone(),
            batch_id: batch_id.clone(),
        });

        Ok(MergeTrainActionResponse {
            contract_version: MERGE_TRAIN_CONTRACT_VERSION,
            accepted: true,
            action: req.action,
            target,
            batch_id,
            sequence: action_event.sequence,
            repo_id: verified_repo_id.to_owned(),
            message,
        })
    }
}

/// Resolve the daemon's portable `waylode-repo-id` from `<common_git_dir>/waylode-repo-id`
/// without spawning Git.
pub fn resolve_owner_repo_id(owner_root: &Path) -> Option<String> {
    let common_git_dir = devmap_extract::paths::registered_common_git_dir(owner_root)?;
    devmap_query::stacked::read_portable_repo_id(&common_git_dir)
}

/// Validate a caller's `waylode_repo_id` and optional `repo_root` against the
/// daemon's owned repository root fail-closed.
pub fn validate_repo_scope(
    owner_root: Option<&Path>,
    requested_repo_id: Option<&str>,
    requested_repo_root: Option<&str>,
    require_repo_id: bool,
) -> Result<Option<String>, String> {
    let owner_root = match owner_root {
        Some(root) => root,
        None => {
            if require_repo_id || requested_repo_id.is_some() || requested_repo_root.is_some() {
                return Err(
                    "daemon has no bound repository root; refusing scoped merge-train operation"
                        .to_owned(),
                );
            }
            return Ok(None);
        }
    };

    if let Some(req_root_str) = requested_repo_root {
        let req_root_trimmed = req_root_str.trim();
        if req_root_trimmed.is_empty() {
            return Err("repo_root must not be empty".to_owned());
        }
        let owner_canon = owner_root
            .canonicalize()
            .map_err(|e| format!("cannot canonicalize daemon repository root: {e}"))?;
        let req_canon = Path::new(req_root_trimmed).canonicalize().map_err(|e| {
            format!("cannot canonicalize requested repo_root {req_root_trimmed:?}: {e}")
        })?;
        if owner_canon != req_canon {
            return Err(format!(
                "requested repo_root {:?} does not match daemon repository root {:?}",
                req_canon.display(),
                owner_canon.display()
            ));
        }
    }

    let disk_repo_id = resolve_owner_repo_id(owner_root);

    match requested_repo_id {
        Some(req_id) => {
            let trimmed = req_id.trim();
            if trimmed.is_empty() {
                return Err("waylode_repo_id must not be empty".to_owned());
            }
            let Some(actual) = disk_repo_id else {
                return Err(
                    "daemon repository has no valid <common_git_dir>/waylode-repo-id; refusing fail-closed"
                        .to_owned(),
                );
            };
            if trimmed != actual {
                return Err(format!(
                    "waylode_repo_id {trimmed:?} does not match daemon repository {actual:?}"
                ));
            }
            Ok(Some(actual))
        }
        None if require_repo_id => Err(
            "waylode_repo_id is required for merge_train_action; refusing fail-closed".to_owned(),
        ),
        None => Ok(disk_repo_id),
    }
}
