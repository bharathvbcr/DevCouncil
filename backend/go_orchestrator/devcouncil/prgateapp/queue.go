package prgateapp

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"time"
)

// JobKind classifies the trigger that created a durable review job.
type JobKind string

const (
	JobKindPullRequest  JobKind = "pull_request"
	JobKindMergeGroup   JobKind = "merge_group"
	JobKindSlashCommand JobKind = "slash_command"
	JobKindBatchSweep   JobKind = "batch_sweep"
)

// InferenceLane separates interactive AWS Bedrock flex-tier jobs from
// asynchronous AWS Bedrock batch-tier sweeps so background load never blocks
// interactive slash commands or PR pushes.
type InferenceLane string

const (
	LaneFlex  InferenceLane = "flex"
	LaneBatch InferenceLane = "batch"
)

// JobStatus tracks the lifecycle of a durable review job.
type JobStatus string

const (
	JobStatusQueued     JobStatus = "queued"
	JobStatusLeased     JobStatus = "leased"
	JobStatusCompleted  JobStatus = "completed"
	JobStatusFailed     JobStatus = "failed"
	JobStatusSuperseded JobStatus = "superseded"
	JobStatusCancelled  JobStatus = "cancelled"
)

// Default job priorities: higher numeric value is claimed first.
const (
	PriorityInteractive = 100 // /review, /describe, /autofix, /ask
	PriorityPullRequest = 50  // pull_request opened / synchronize / reopened
	PriorityBatch       = 10  // deferred or scheduled batch sweeps

	DefaultLeaseTTL    = 2 * time.Minute
	DefaultMaxAttempts = 3
)

// Sentinel errors returned by JobStore implementations.
var (
	ErrQueueFull        = errors.New("durable review queue is at capacity")
	ErrJobNotFound      = errors.New("review job not found")
	ErrLeaseLost        = errors.New("review job lease is no longer held by worker")
	ErrStoreUnavailable = errors.New("durable job store unavailable")
)

// PRKey uniquely identifies a pull request across installations and repositories.
type PRKey struct {
	InstallationID int64  `json:"installation_id"`
	Owner          string `json:"owner"`
	Repo           string `json:"repo"`
	PullNumber     int    `json:"pull_number"`
}

// String returns a canonical string key for PRKey.
func (k PRKey) String() string {
	return fmt.Sprintf("%d:%s/%s#%d", k.InstallationID, strings.ToLower(strings.TrimSpace(k.Owner)), strings.ToLower(strings.TrimSpace(k.Repo)), k.PullNumber)
}

// Valid reports whether PRKey has all required fields populated.
func (k PRKey) Valid() bool {
	return k.InstallationID > 0 && strings.TrimSpace(k.Owner) != "" && strings.TrimSpace(k.Repo) != "" && k.PullNumber > 0
}

// ReviewJob is one durable review work item persisted by IngressService and
// claimed by ReviewWorkerPool.
type ReviewJob struct {
	ID                   string        `json:"id"`
	DeliveryID           string        `json:"delivery_id"`
	Kind                 JobKind       `json:"kind"`
	Lane                 InferenceLane `json:"lane"`
	Priority             int           `json:"priority"`
	Status               JobStatus     `json:"status"`
	InstallationID       int64         `json:"installation_id"`
	RepositoryID         int64         `json:"repository_id"`
	Owner                string        `json:"owner"`
	Repo                 string        `json:"repo"`
	RepositoryFullName   string        `json:"repository_full_name"`
	RepositoryOwnerID    int64         `json:"repository_owner_id"`
	RepositoryPrivate    bool          `json:"repository_private"`
	RepositoryVisibility string        `json:"repository_visibility"`
	CloneURL             string        `json:"clone_url"`
	PullNumber           int           `json:"pull_number"`
	BaseRef              string        `json:"base_ref,omitempty"`
	BaseSHA              string        `json:"base_sha,omitempty"`
	HeadSHA              string        `json:"head_sha,omitempty"`
	HeadRef              string        `json:"head_ref,omitempty"`
	IsFork               bool          `json:"is_fork"`
	CrossRepository      bool          `json:"cross_repository,omitempty"`
	Command              SlashCommand  `json:"command,omitempty"`
	CommandArgs          string        `json:"command_args,omitempty"`
	CommentID            int64         `json:"comment_id,omitempty"`
	CommentAuthor        string        `json:"comment_author,omitempty"`
	Attempts             int           `json:"attempts"`
	MaxAttempts          int           `json:"max_attempts"`
	LeaseOwner           string        `json:"lease_owner,omitempty"`
	LeaseExpiresAt       time.Time     `json:"lease_expires_at,omitempty"`
	SupersededBy         string        `json:"superseded_by,omitempty"`
	LastError            string        `json:"last_error,omitempty"`
	CreatedAt            time.Time     `json:"created_at"`
	UpdatedAt            time.Time     `json:"updated_at"`
}

// PRKey returns the canonical PRKey for this job.
func (j ReviewJob) PRKey() PRKey {
	return PRKey{
		InstallationID: j.InstallationID,
		Owner:          j.Owner,
		Repo:           j.Repo,
		PullNumber:     j.PullNumber,
	}
}

// IsPublicRepo reports whether the job's repository is unambiguously public.
func (j ReviewJob) IsPublicRepo() bool {
	return RepositoryBody{
		Private:    j.RepositoryPrivate,
		Visibility: j.RepositoryVisibility,
	}.IsPublic()
}

// NormalizedVisibility returns `"public"`, `"private"`, or `"internal"`.
func (j ReviewJob) NormalizedVisibility() string {
	return RepositoryBody{
		Private:    j.RepositoryPrivate,
		Visibility: j.RepositoryVisibility,
	}.NormalizedVisibility()
}

// PRReviewState persists per-PR state across worker restarts and multiple
// replicas so incremental re-push diffing and sticky comment updates work
// reliably.
type PRReviewState struct {
	InstallationID  int64     `json:"installation_id"`
	Owner           string    `json:"owner"`
	Repo            string    `json:"repo"`
	PullNumber      int       `json:"pull_number"`
	LastReviewedSHA string    `json:"last_reviewed_sha,omitempty"`
	StickyCommentID int64     `json:"sticky_comment_id,omitempty"`
	ActiveHeadSHA   string    `json:"active_head_sha,omitempty"`
	BaseSHA         string    `json:"base_sha,omitempty"`
	HeadRef         string    `json:"head_ref,omitempty"`
	IsFork          bool      `json:"is_fork"`
	UpdatedAt       time.Time `json:"updated_at"`
}

// PRKey returns the canonical PRKey for this state record.
func (s PRReviewState) PRKey() PRKey {
	return PRKey{
		InstallationID: s.InstallationID,
		Owner:          s.Owner,
		Repo:           s.Repo,
		PullNumber:     s.PullNumber,
	}
}

// EnqueueResult reports the outcome of EnqueueJob, including any earlier
// queued jobs superseded by head-SHA coalescing.
type EnqueueResult struct {
	Job           ReviewJob `json:"job"`
	SupersededIDs []string  `json:"superseded_ids,omitempty"`
}

// QueueStats summarizes current durable queue depth by status and lane.
type QueueStats struct {
	QueuedFlex  int `json:"queued_flex"`
	QueuedBatch int `json:"queued_batch"`
	Leased      int `json:"leased"`
	Completed   int `json:"completed"`
	Failed      int `json:"failed"`
	Superseded  int `json:"superseded"`
}

// JobStore is the durable persistence contract shared by IngressService and
// ReviewWorkerPool (backed by PostgreSQL/SQLite via SQLJobStore or atomic
// on-disk persistence via FileJobStore).
type JobStore interface {
	// RecordDelivery atomically checks and records deliveryID with ttl.
	// Returns (true, nil) if deliveryID was already recorded and not expired.
	RecordDelivery(ctx context.Context, deliveryID string, ttl time.Duration) (duplicate bool, err error)

	// RemoveDelivery deletes deliveryID so a transient failure does not
	// permanently suppress GitHub redeliveries.
	RemoveDelivery(ctx context.Context, deliveryID string) error

	// EnqueueJob persists a new review job. For JobKindPullRequest, earlier
	// queued pull_request jobs for the same PRKey are atomically marked
	// JobStatusSuperseded so rapid re-pushes coalesce onto the latest head SHA.
	EnqueueJob(ctx context.Context, job ReviewJob) (EnqueueResult, error)

	// ClaimJob atomically claims the highest-priority eligible job matching
	// lanes (either queued, or leased with an expired lease) for workerID with
	// leaseTTL. Returns (ReviewJob{}, false, nil) when no eligible job exists.
	ClaimJob(ctx context.Context, workerID string, lanes []InferenceLane, leaseTTL time.Duration) (ReviewJob, bool, error)

	// RenewLease extends the lease of a currently leased job held by workerID.
	RenewLease(ctx context.Context, jobID, workerID string, leaseTTL time.Duration) error

	// CompleteJob marks a leased job held by workerID as completed.
	CompleteJob(ctx context.Context, jobID, workerID string) error

	// FailJob marks a leased job held by workerID as failed, or requeues it
	// when requeue is true and attempts < max_attempts.
	FailJob(ctx context.Context, jobID, workerID, reason string, requeue bool) error

	// GetJob returns a job by ID.
	GetJob(ctx context.Context, jobID string) (ReviewJob, bool, error)

	// GetPRState returns the persisted per-PR review state for key.
	GetPRState(ctx context.Context, key PRKey) (PRReviewState, bool, error)

	// UpsertPRState persists per-PR review state (`last_reviewed_sha`,
	// `sticky_comment_id`, `active_head_sha`, etc.).
	UpsertPRState(ctx context.Context, state PRReviewState) error

	// Stats returns aggregate counts for observability and testing.
	Stats(ctx context.Context) (QueueStats, error)
}
