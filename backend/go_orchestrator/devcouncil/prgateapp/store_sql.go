package prgateapp

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"sync/atomic"
	"time"
)

// SQLDialect selects placeholder syntax and dialect-specific SQL for SQLJobStore.
type SQLDialect string

const (
	DialectPostgres SQLDialect = "postgres"
	DialectSQLite   SQLDialect = "sqlite"
)

// SQLJobStore implements JobStore using Go's standard library `database/sql`
// against either PostgreSQL or SQLite (caller supplies the `*sql.DB` opened
// with any compatible driver).
type SQLJobStore struct {
	db             *sql.DB
	dialect        SQLDialect
	maxPendingJobs int
	nowFn          func() time.Time
	seq            atomic.Uint64
}

// SQLJobStoreConfig configures SQLJobStore.
type SQLJobStoreConfig struct {
	DB             *sql.DB
	Dialect        SQLDialect
	MaxPendingJobs int
	Now            func() time.Time
}

// NewSQLJobStore creates a SQLJobStore for PostgreSQL or SQLite.
// Call EnsureSchema(ctx) once at startup to initialize tables and indexes.
func NewSQLJobStore(cfg SQLJobStoreConfig) (*SQLJobStore, error) {
	if cfg.DB == nil {
		return nil, errors.New("SQLJobStore requires a non-nil *sql.DB")
	}
	dialect := cfg.Dialect
	if dialect == "" {
		dialect = DialectPostgres
	}
	if dialect != DialectPostgres && dialect != DialectSQLite {
		return nil, fmt.Errorf("unsupported SQLDialect %q", dialect)
	}
	nowFn := cfg.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	return &SQLJobStore{
		db:             cfg.DB,
		dialect:        dialect,
		maxPendingJobs: cfg.MaxPendingJobs,
		nowFn:          nowFn,
	}, nil
}

func (s *SQLJobStore) rebind(query string) string {
	if s.dialect != DialectPostgres {
		return query
	}
	var b strings.Builder
	argIdx := 1
	for i := 0; i < len(query); i++ {
		if query[i] == '?' {
			fmt.Fprintf(&b, "$%d", argIdx)
			argIdx++
		} else {
			b.WriteByte(query[i])
		}
	}
	return b.String()
}

// SchemaStatements returns the idempotent DDL statements for PostgreSQL or SQLite.
func (s *SQLJobStore) SchemaStatements() []string {
	return []string{
		`CREATE TABLE IF NOT EXISTS pr_deliveries (
			delivery_id TEXT PRIMARY KEY,
			expires_at_unix BIGINT NOT NULL
		)`,
		`CREATE TABLE IF NOT EXISTS pr_review_jobs (
			id TEXT PRIMARY KEY,
			delivery_id TEXT NOT NULL,
			kind TEXT NOT NULL,
			lane TEXT NOT NULL,
			priority INTEGER NOT NULL,
			status TEXT NOT NULL,
			pr_key TEXT NOT NULL,
			payload_json TEXT NOT NULL,
			attempts INTEGER NOT NULL DEFAULT 0,
			max_attempts INTEGER NOT NULL DEFAULT 3,
			lease_owner TEXT NOT NULL DEFAULT '',
			lease_expires_at_unix BIGINT NOT NULL DEFAULT 0,
			superseded_by TEXT NOT NULL DEFAULT '',
			last_error TEXT NOT NULL DEFAULT '',
			created_at_unix BIGINT NOT NULL,
			updated_at_unix BIGINT NOT NULL
		)`,
		`CREATE INDEX IF NOT EXISTS idx_pr_review_jobs_claim ON pr_review_jobs (status, lane, priority DESC, created_at_unix ASC)`,
		`CREATE INDEX IF NOT EXISTS idx_pr_review_jobs_coalesce ON pr_review_jobs (pr_key, kind, status)`,
		`CREATE TABLE IF NOT EXISTS pr_review_state (
			pr_key TEXT PRIMARY KEY,
			installation_id BIGINT NOT NULL,
			owner TEXT NOT NULL,
			repo TEXT NOT NULL,
			pull_number INTEGER NOT NULL,
			last_reviewed_sha TEXT NOT NULL DEFAULT '',
			sticky_comment_id BIGINT NOT NULL DEFAULT 0,
			active_head_sha TEXT NOT NULL DEFAULT '',
			base_sha TEXT NOT NULL DEFAULT '',
			head_ref TEXT NOT NULL DEFAULT '',
			is_fork BOOLEAN NOT NULL DEFAULT FALSE,
			updated_at_unix BIGINT NOT NULL
		)`,
	}
}

// EnsureSchema creates the required tables and indexes if they do not exist.
func (s *SQLJobStore) EnsureSchema(ctx context.Context) error {
	for _, stmt := range s.SchemaStatements() {
		if _, err := s.db.ExecContext(ctx, stmt); err != nil {
			return fmt.Errorf("ensure schema: %w", err)
		}
	}
	return nil
}

// RecordDelivery implements JobStore.
func (s *SQLJobStore) RecordDelivery(ctx context.Context, deliveryID string, ttl time.Duration) (bool, error) {
	deliveryID = strings.TrimSpace(deliveryID)
	if deliveryID == "" {
		return false, errors.New("deliveryID is required")
	}
	if ttl <= 0 {
		ttl = DefaultDeliveryTTL
	}
	nowUnix := s.nowFn().UTC().Unix()
	expUnix := s.nowFn().UTC().Add(ttl).Unix()

	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return false, fmt.Errorf("%w: %v", ErrStoreUnavailable, err)
	}
	defer func() { _ = tx.Rollback() }()

	_, _ = tx.ExecContext(ctx, s.rebind(`DELETE FROM pr_deliveries WHERE delivery_id = ? AND expires_at_unix <= ?`), deliveryID, nowUnix)

	var existingExp int64
	err = tx.QueryRowContext(ctx, s.rebind(`SELECT expires_at_unix FROM pr_deliveries WHERE delivery_id = ?`), deliveryID).Scan(&existingExp)
	if err == nil && existingExp > nowUnix {
		return true, nil
	}
	if err != nil && !errors.Is(err, sql.ErrNoRows) {
		return false, err
	}

	if _, err := tx.ExecContext(ctx, s.rebind(`INSERT INTO pr_deliveries (delivery_id, expires_at_unix) VALUES (?, ?)`), deliveryID, expUnix); err != nil {
		return false, err
	}
	if err := tx.Commit(); err != nil {
		return false, err
	}
	return false, nil
}

// RemoveDelivery implements JobStore.
func (s *SQLJobStore) RemoveDelivery(ctx context.Context, deliveryID string) error {
	_, err := s.db.ExecContext(ctx, s.rebind(`DELETE FROM pr_deliveries WHERE delivery_id = ?`), deliveryID)
	return err
}

// EnqueueJob implements JobStore with transactional head-SHA coalescing.
func (s *SQLJobStore) EnqueueJob(ctx context.Context, job ReviewJob) (EnqueueResult, error) {
	now := s.nowFn().UTC()
	nowUnix := now.Unix()
	if strings.TrimSpace(job.ID) == "" {
		seq := s.seq.Add(1)
		job.ID = fmt.Sprintf("job-%d-%d", now.UnixNano(), seq)
	}
	if job.Lane == "" {
		job.Lane = LaneFlex
	}
	if job.MaxAttempts <= 0 {
		job.MaxAttempts = DefaultMaxAttempts
	}
	if job.Priority == 0 {
		switch job.Kind {
		case JobKindSlashCommand:
			job.Priority = PriorityInteractive
		case JobKindBatchSweep:
			job.Priority = PriorityBatch
		default:
			job.Priority = PriorityPullRequest
		}
	}
	job.Status = JobStatusQueued
	job.CreatedAt = now
	job.UpdatedAt = now

	payloadBytes, err := json.Marshal(job)
	if err != nil {
		return EnqueueResult{}, err
	}

	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return EnqueueResult{}, fmt.Errorf("%w: %v", ErrStoreUnavailable, err)
	}
	defer func() { _ = tx.Rollback() }()

	if s.maxPendingJobs > 0 {
		var pending int
		if err := tx.QueryRowContext(ctx, s.rebind(`SELECT COUNT(*) FROM pr_review_jobs WHERE status = ?`), string(JobStatusQueued)).Scan(&pending); err != nil {
			return EnqueueResult{}, err
		}
		if pending >= s.maxPendingJobs {
			return EnqueueResult{}, ErrQueueFull
		}
	}

	prKey := job.PRKey().String()
	var supersededIDs []string
	if job.Kind == JobKindPullRequest && job.PRKey().Valid() {
		rows, err := tx.QueryContext(ctx, s.rebind(`SELECT id FROM pr_review_jobs WHERE pr_key = ? AND kind = ? AND status = ?`), prKey, string(JobKindPullRequest), string(JobStatusQueued))
		if err != nil {
			return EnqueueResult{}, err
		}
		for rows.Next() {
			var sid string
			if scanErr := rows.Scan(&sid); scanErr == nil {
				supersededIDs = append(supersededIDs, sid)
			}
		}
		_ = rows.Close()
		if len(supersededIDs) > 0 {
			if _, err := tx.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = ?, superseded_by = ?, updated_at_unix = ? WHERE pr_key = ? AND kind = ? AND status = ?`),
				string(JobStatusSuperseded), job.ID, nowUnix, prKey, string(JobKindPullRequest), string(JobStatusQueued)); err != nil {
				return EnqueueResult{}, err
			}
		}
	}

	if _, err := tx.ExecContext(ctx, s.rebind(`INSERT INTO pr_review_jobs (
		id, delivery_id, kind, lane, priority, status, pr_key, payload_json,
		attempts, max_attempts, lease_owner, lease_expires_at_unix, superseded_by, last_error,
		created_at_unix, updated_at_unix
	) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, '', 0, '', '', ?, ?)`),
		job.ID, job.DeliveryID, string(job.Kind), string(job.Lane), job.Priority,
		string(job.Status), prKey, string(payloadBytes), job.Attempts, job.MaxAttempts, nowUnix, nowUnix); err != nil {
		return EnqueueResult{}, err
	}

	if err := tx.Commit(); err != nil {
		return EnqueueResult{}, err
	}
	return EnqueueResult{Job: job, SupersededIDs: supersededIDs}, nil
}

// ClaimJob implements JobStore with lease-timeout reclamation and lane filtering.
func (s *SQLJobStore) ClaimJob(ctx context.Context, workerID string, lanes []InferenceLane, leaseTTL time.Duration) (ReviewJob, bool, error) {
	workerID = strings.TrimSpace(workerID)
	if workerID == "" {
		return ReviewJob{}, false, errors.New("workerID is required")
	}
	if leaseTTL <= 0 {
		leaseTTL = DefaultLeaseTTL
	}
	now := s.nowFn().UTC()
	nowUnix := now.Unix()
	leaseExpUnix := now.Add(leaseTTL).Unix()

	tx, err := s.db.BeginTx(ctx, nil)
	if err != nil {
		return ReviewJob{}, false, fmt.Errorf("%w: %v", ErrStoreUnavailable, err)
	}
	defer func() { _ = tx.Rollback() }()

	// Fail expired leases that exhausted max_attempts; requeue others.
	_, _ = tx.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = ?, lease_owner = '', lease_expires_at_unix = 0, last_error = 'lease expired after max attempts', updated_at_unix = ? WHERE status = ? AND lease_expires_at_unix > 0 AND lease_expires_at_unix <= ? AND attempts >= max_attempts`),
		string(JobStatusFailed), nowUnix, string(JobStatusLeased), nowUnix)
	_, _ = tx.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = ?, lease_owner = '', lease_expires_at_unix = 0, updated_at_unix = ? WHERE status = ? AND lease_expires_at_unix > 0 AND lease_expires_at_unix <= ? AND attempts < max_attempts`),
		string(JobStatusQueued), nowUnix, string(JobStatusLeased), nowUnix)

	var query string
	var args []any
	args = append(args, string(JobStatusQueued))
	if len(lanes) > 0 {
		placeholders := make([]string, len(lanes))
		for i, l := range lanes {
			placeholders[i] = "?"
			args = append(args, string(l))
		}
		query = fmt.Sprintf(`SELECT id, payload_json, attempts, max_attempts FROM pr_review_jobs WHERE status = ? AND lane IN (%s) ORDER BY priority DESC, created_at_unix ASC, id ASC LIMIT 1`, strings.Join(placeholders, ","))
	} else {
		query = `SELECT id, payload_json, attempts, max_attempts FROM pr_review_jobs WHERE status = ? ORDER BY priority DESC, created_at_unix ASC, id ASC LIMIT 1`
	}

	var id, payloadJSON string
	var attempts, maxAttempts int
	err = tx.QueryRowContext(ctx, s.rebind(query), args...).Scan(&id, &payloadJSON, &attempts, &maxAttempts)
	if errors.Is(err, sql.ErrNoRows) {
		_ = tx.Commit()
		return ReviewJob{}, false, nil
	}
	if err != nil {
		return ReviewJob{}, false, err
	}

	res, err := tx.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = ?, lease_owner = ?, lease_expires_at_unix = ?, attempts = attempts + 1, updated_at_unix = ? WHERE id = ? AND status = ?`),
		string(JobStatusLeased), workerID, leaseExpUnix, nowUnix, id, string(JobStatusQueued))
	if err != nil {
		return ReviewJob{}, false, err
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		return ReviewJob{}, false, nil
	}
	if err := tx.Commit(); err != nil {
		return ReviewJob{}, false, err
	}

	var job ReviewJob
	if err := json.Unmarshal([]byte(payloadJSON), &job); err != nil {
		return ReviewJob{}, false, err
	}
	job.Status = JobStatusLeased
	job.LeaseOwner = workerID
	job.LeaseExpiresAt = now.Add(leaseTTL)
	job.Attempts = attempts + 1
	job.MaxAttempts = maxAttempts
	job.UpdatedAt = now
	return job, true, nil
}

// RenewLease implements JobStore.
func (s *SQLJobStore) RenewLease(ctx context.Context, jobID, workerID string, leaseTTL time.Duration) error {
	if leaseTTL <= 0 {
		leaseTTL = DefaultLeaseTTL
	}
	now := s.nowFn().UTC()
	res, err := s.db.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET lease_expires_at_unix = ?, updated_at_unix = ? WHERE id = ? AND status = ? AND lease_owner = ?`),
		now.Add(leaseTTL).Unix(), now.Unix(), jobID, string(JobStatusLeased), workerID)
	if err != nil {
		return err
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		return ErrLeaseLost
	}
	return nil
}

// CompleteJob implements JobStore.
func (s *SQLJobStore) CompleteJob(ctx context.Context, jobID, workerID string) error {
	nowUnix := s.nowFn().UTC().Unix()
	res, err := s.db.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = ?, lease_owner = '', lease_expires_at_unix = 0, updated_at_unix = ? WHERE id = ? AND status = ? AND lease_owner = ?`),
		string(JobStatusCompleted), nowUnix, jobID, string(JobStatusLeased), workerID)
	if err != nil {
		return err
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		return ErrLeaseLost
	}
	return nil
}

// FailJob implements JobStore.
func (s *SQLJobStore) FailJob(ctx context.Context, jobID, workerID, reason string, requeue bool) error {
	nowUnix := s.nowFn().UTC().Unix()
	if requeue {
		res, err := s.db.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = CASE WHEN attempts < max_attempts THEN ? ELSE ? END, lease_owner = '', lease_expires_at_unix = 0, last_error = ?, updated_at_unix = ? WHERE id = ? AND status = ? AND lease_owner = ?`),
			string(JobStatusQueued), string(JobStatusFailed), reason, nowUnix, jobID, string(JobStatusLeased), workerID)
		if err != nil {
			return err
		}
		if affected, _ := res.RowsAffected(); affected == 0 {
			return ErrLeaseLost
		}
		return nil
	}
	res, err := s.db.ExecContext(ctx, s.rebind(`UPDATE pr_review_jobs SET status = ?, lease_owner = '', lease_expires_at_unix = 0, last_error = ?, updated_at_unix = ? WHERE id = ? AND status = ? AND lease_owner = ?`),
		string(JobStatusFailed), reason, nowUnix, jobID, string(JobStatusLeased), workerID)
	if err != nil {
		return err
	}
	if affected, _ := res.RowsAffected(); affected == 0 {
		return ErrLeaseLost
	}
	return nil
}

// GetJob implements JobStore.
func (s *SQLJobStore) GetJob(ctx context.Context, jobID string) (ReviewJob, bool, error) {
	var payloadJSON, status, leaseOwner, supersededBy, lastError string
	var attempts, maxAttempts int
	var leaseExpUnix, updatedUnix int64
	err := s.db.QueryRowContext(ctx, s.rebind(`SELECT payload_json, status, attempts, max_attempts, lease_owner, lease_expires_at_unix, superseded_by, last_error, updated_at_unix FROM pr_review_jobs WHERE id = ?`), jobID).
		Scan(&payloadJSON, &status, &attempts, &maxAttempts, &leaseOwner, &leaseExpUnix, &supersededBy, &lastError, &updatedUnix)
	if errors.Is(err, sql.ErrNoRows) {
		return ReviewJob{}, false, nil
	}
	if err != nil {
		return ReviewJob{}, false, err
	}
	var job ReviewJob
	if err := json.Unmarshal([]byte(payloadJSON), &job); err != nil {
		return ReviewJob{}, false, err
	}
	job.Status = JobStatus(status)
	job.Attempts = attempts
	job.MaxAttempts = maxAttempts
	job.LeaseOwner = leaseOwner
	if leaseExpUnix > 0 {
		job.LeaseExpiresAt = time.Unix(leaseExpUnix, 0).UTC()
	}
	job.SupersededBy = supersededBy
	job.LastError = lastError
	job.UpdatedAt = time.Unix(updatedUnix, 0).UTC()
	return job, true, nil
}

// GetPRState implements JobStore.
func (s *SQLJobStore) GetPRState(ctx context.Context, key PRKey) (PRReviewState, bool, error) {
	var st PRReviewState
	var updatedUnix int64
	err := s.db.QueryRowContext(ctx, s.rebind(`SELECT installation_id, owner, repo, pull_number, last_reviewed_sha, sticky_comment_id, active_head_sha, base_sha, head_ref, is_fork, updated_at_unix FROM pr_review_state WHERE pr_key = ?`), key.String()).
		Scan(&st.InstallationID, &st.Owner, &st.Repo, &st.PullNumber, &st.LastReviewedSHA, &st.StickyCommentID, &st.ActiveHeadSHA, &st.BaseSHA, &st.HeadRef, &st.IsFork, &updatedUnix)
	if errors.Is(err, sql.ErrNoRows) {
		return PRReviewState{}, false, nil
	}
	if err != nil {
		return PRReviewState{}, false, err
	}
	st.UpdatedAt = time.Unix(updatedUnix, 0).UTC()
	return st, true, nil
}

// UpsertPRState implements JobStore.
func (s *SQLJobStore) UpsertPRState(ctx context.Context, state PRReviewState) error {
	if !state.PRKey().Valid() {
		return errors.New("invalid PRReviewState key")
	}
	nowUnix := s.nowFn().UTC().Unix()
	_, err := s.db.ExecContext(ctx, s.rebind(`INSERT INTO pr_review_state (
		pr_key, installation_id, owner, repo, pull_number, last_reviewed_sha,
		sticky_comment_id, active_head_sha, base_sha, head_ref, is_fork, updated_at_unix
	) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
	ON CONFLICT (pr_key) DO UPDATE SET
		last_reviewed_sha = excluded.last_reviewed_sha,
		sticky_comment_id = excluded.sticky_comment_id,
		active_head_sha = excluded.active_head_sha,
		base_sha = excluded.base_sha,
		head_ref = excluded.head_ref,
		is_fork = excluded.is_fork,
		updated_at_unix = excluded.updated_at_unix`),
		state.PRKey().String(), state.InstallationID, state.Owner, state.Repo, state.PullNumber,
		state.LastReviewedSHA, state.StickyCommentID, state.ActiveHeadSHA, state.BaseSHA,
		state.HeadRef, state.IsFork, nowUnix)
	return err
}

// Stats implements JobStore.
func (s *SQLJobStore) Stats(ctx context.Context) (QueueStats, error) {
	rows, err := s.db.QueryContext(ctx, `SELECT status, lane, COUNT(*) FROM pr_review_jobs GROUP BY status, lane`)
	if err != nil {
		return QueueStats{}, err
	}
	defer rows.Close()
	var st QueueStats
	for rows.Next() {
		var status, lane string
		var count int
		if err := rows.Scan(&status, &lane, &count); err != nil {
			return QueueStats{}, err
		}
		switch JobStatus(status) {
		case JobStatusQueued:
			if InferenceLane(lane) == LaneBatch {
				st.QueuedBatch += count
			} else {
				st.QueuedFlex += count
			}
		case JobStatusLeased:
			st.Leased += count
		case JobStatusCompleted:
			st.Completed += count
		case JobStatusFailed:
			st.Failed += count
		case JobStatusSuperseded:
			st.Superseded += count
		}
	}
	return st, nil
}
