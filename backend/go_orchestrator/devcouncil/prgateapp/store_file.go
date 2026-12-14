package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"
)

// FileJobStoreConfig configures a durable atomic-file-backed (or in-memory
// when Path is empty) JobStore.
type FileJobStoreConfig struct {
	// Path is the durable JSON state file path. When empty, the store runs
	// purely in memory (useful for ephemeral unit tests).
	Path string
	// MaxPendingJobs bounds queued jobs (0 = unlimited).
	MaxPendingJobs int
	// Now overrides time.Now for deterministic tests.
	Now func() time.Time
}

type fileStoreSnapshot struct {
	Schema     int                      `json:"schema"`
	NextSeq    uint64                   `json:"next_seq"`
	Deliveries map[string]time.Time     `json:"deliveries"`
	Jobs       map[string]ReviewJob     `json:"jobs"`
	PRStates   map[string]PRReviewState `json:"pr_states"`
}

// FileJobStore implements JobStore with zero external dependencies.
// When Path is configured, every mutation is atomically persisted via
// write-temp -> fsync -> rename so queued jobs, delivery deduplication records,
// and per-PR review state survive process restarts without dropping reviews.
type FileJobStore struct {
	path           string
	maxPendingJobs int
	nowFn          func() time.Time

	mu       sync.Mutex
	nextSeq  uint64
	delivs   map[string]time.Time
	jobs     map[string]ReviewJob
	prStates map[string]PRReviewState
	notifyCh chan struct{}
}

// NewFileJobStore opens or creates a durable FileJobStore at cfg.Path (or an
// in-memory store when cfg.Path is empty).
func NewFileJobStore(cfg FileJobStoreConfig) (*FileJobStore, error) {
	nowFn := cfg.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	s := &FileJobStore{
		path:           strings.TrimSpace(cfg.Path),
		maxPendingJobs: cfg.MaxPendingJobs,
		nowFn:          nowFn,
		delivs:         make(map[string]time.Time),
		jobs:           make(map[string]ReviewJob),
		prStates:       make(map[string]PRReviewState),
		notifyCh:       make(chan struct{}, 1),
	}
	if s.path != "" {
		if err := s.loadLocked(); err != nil {
			return nil, err
		}
	}
	return s, nil
}

// NewMemoryJobStore constructs an in-memory JobStore with optional pending cap.
func NewMemoryJobStore(maxPendingJobs int) *FileJobStore {
	s, _ := NewFileJobStore(FileJobStoreConfig{MaxPendingJobs: maxPendingJobs})
	return s
}

// Notify returns a channel signaled whenever new work is enqueued or requeued.
func (s *FileJobStore) Notify() <-chan struct{} {
	return s.notifyCh
}

func (s *FileJobStore) signal() {
	select {
	case s.notifyCh <- struct{}{}:
	default:
	}
}

func (s *FileJobStore) loadLocked() error {
	data, err := os.ReadFile(s.path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		return fmt.Errorf("read durable job store %q: %w", s.path, err)
	}
	if len(strings.TrimSpace(string(data))) == 0 {
		return nil
	}
	var snap fileStoreSnapshot
	if err := json.Unmarshal(data, &snap); err != nil {
		return fmt.Errorf("decode durable job store %q: %w", s.path, err)
	}
	s.nextSeq = snap.NextSeq
	if snap.Deliveries != nil {
		s.delivs = snap.Deliveries
	}
	if snap.Jobs != nil {
		s.jobs = snap.Jobs
	}
	if snap.PRStates != nil {
		s.prStates = snap.PRStates
	}
	return nil
}

func (s *FileJobStore) persistLocked() error {
	if s.path == "" {
		return nil
	}
	dir := filepath.Dir(s.path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create durable store dir: %w", err)
	}
	snap := fileStoreSnapshot{
		Schema:     1,
		NextSeq:    s.nextSeq,
		Deliveries: s.delivs,
		Jobs:       s.jobs,
		PRStates:   s.prStates,
	}
	raw, err := json.Marshal(snap)
	if err != nil {
		return fmt.Errorf("marshal durable store: %w", err)
	}
	tmp, err := os.CreateTemp(dir, ".prgateapp-store-*.tmp")
	if err != nil {
		return fmt.Errorf("create temp durable store file: %w", err)
	}
	tmpName := tmp.Name()
	if _, err := tmp.Write(raw); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return fmt.Errorf("write temp durable store file: %w", err)
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		_ = os.Remove(tmpName)
		return fmt.Errorf("fsync temp durable store file: %w", err)
	}
	if err := tmp.Close(); err != nil {
		_ = os.Remove(tmpName)
		return fmt.Errorf("close temp durable store file: %w", err)
	}
	if err := os.Rename(tmpName, s.path); err != nil {
		_ = os.Remove(tmpName)
		return fmt.Errorf("atomic rename durable store: %w", err)
	}
	return nil
}

func (s *FileJobStore) evictExpiredDeliveriesLocked(now time.Time) {
	for id, exp := range s.delivs {
		if !now.Before(exp) {
			delete(s.delivs, id)
		}
	}
}

// RecordDelivery implements JobStore.
func (s *FileJobStore) RecordDelivery(ctx context.Context, deliveryID string, ttl time.Duration) (bool, error) {
	if err := ctx.Err(); err != nil {
		return false, err
	}
	deliveryID = strings.TrimSpace(deliveryID)
	if deliveryID == "" {
		return false, errors.New("deliveryID is required")
	}
	if ttl <= 0 {
		ttl = DefaultDeliveryTTL
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.nowFn().UTC()
	s.evictExpiredDeliveriesLocked(now)
	if exp, ok := s.delivs[deliveryID]; ok && now.Before(exp) {
		return true, nil
	}
	s.delivs[deliveryID] = now.Add(ttl)
	if err := s.persistLocked(); err != nil {
		delete(s.delivs, deliveryID)
		return false, err
	}
	return false, nil
}

// RemoveDelivery implements JobStore.
func (s *FileJobStore) RemoveDelivery(ctx context.Context, deliveryID string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.delivs[deliveryID]; !ok {
		return nil
	}
	delete(s.delivs, deliveryID)
	return s.persistLocked()
}

// EnqueueJob implements JobStore with head-SHA coalescing for pull_request jobs.
func (s *FileJobStore) EnqueueJob(ctx context.Context, job ReviewJob) (EnqueueResult, error) {
	if err := ctx.Err(); err != nil {
		return EnqueueResult{}, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	if s.maxPendingJobs > 0 {
		pending := 0
		for _, existing := range s.jobs {
			if existing.Status == JobStatusQueued {
				pending++
			}
		}
		if pending >= s.maxPendingJobs {
			return EnqueueResult{}, ErrQueueFull
		}
	}

	now := s.nowFn().UTC()
	s.nextSeq++
	if strings.TrimSpace(job.ID) == "" {
		job.ID = fmt.Sprintf("job-%d-%d", now.UnixNano(), s.nextSeq)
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

	// Head-SHA coalescing: supersede earlier queued pull_request jobs for the
	// same PR so rapid re-pushes run once for the latest head SHA.
	var supersededIDs []string
	if job.Kind == JobKindPullRequest && job.PRKey().Valid() {
		targetPR := job.PRKey().String()
		for id, existing := range s.jobs {
			if existing.Status == JobStatusQueued && existing.Kind == JobKindPullRequest && existing.PRKey().String() == targetPR {
				existing.Status = JobStatusSuperseded
				existing.SupersededBy = job.ID
				existing.UpdatedAt = now
				s.jobs[id] = existing
				supersededIDs = append(supersededIDs, id)
			}
		}
		sort.Strings(supersededIDs)
	}

	s.jobs[job.ID] = job

	// Track latest active head SHA in PR state if known.
	if job.PRKey().Valid() && job.HeadSHA != "" {
		prKey := job.PRKey().String()
		st := s.prStates[prKey]
		st.InstallationID = job.InstallationID
		st.Owner = job.Owner
		st.Repo = job.Repo
		st.PullNumber = job.PullNumber
		st.ActiveHeadSHA = job.HeadSHA
		if job.BaseSHA != "" {
			st.BaseSHA = job.BaseSHA
		}
		if job.HeadRef != "" {
			st.HeadRef = job.HeadRef
		}
		st.IsFork = job.IsFork
		st.UpdatedAt = now
		s.prStates[prKey] = st
	}

	if err := s.persistLocked(); err != nil {
		delete(s.jobs, job.ID)
		return EnqueueResult{}, err
	}
	s.signal()
	return EnqueueResult{
		Job:           job,
		SupersededIDs: supersededIDs,
	}, nil
}

// ClaimJob implements JobStore with lane filtering, priority ordering, and
// lease-timeout reclamation.
func (s *FileJobStore) ClaimJob(ctx context.Context, workerID string, lanes []InferenceLane, leaseTTL time.Duration) (ReviewJob, bool, error) {
	if err := ctx.Err(); err != nil {
		return ReviewJob{}, false, err
	}
	workerID = strings.TrimSpace(workerID)
	if workerID == "" {
		return ReviewJob{}, false, errors.New("workerID is required")
	}
	if leaseTTL <= 0 {
		leaseTTL = DefaultLeaseTTL
	}

	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.nowFn().UTC()
	var candidates []ReviewJob
	for id, j := range s.jobs {
		// Reclaim expired leases automatically.
		if j.Status == JobStatusLeased && !j.LeaseExpiresAt.IsZero() && !now.Before(j.LeaseExpiresAt) {
			if j.Attempts >= j.MaxAttempts {
				j.Status = JobStatusFailed
				j.LastError = "lease expired after max attempts"
				j.UpdatedAt = now
				s.jobs[id] = j
				continue
			}
			j.Status = JobStatusQueued
			j.LeaseOwner = ""
			j.LeaseExpiresAt = time.Time{}
			j.UpdatedAt = now
			s.jobs[id] = j
		}
		if j.Status != JobStatusQueued {
			continue
		}
		if len(lanes) > 0 && !slices.Contains(lanes, j.Lane) {
			continue
		}
		candidates = append(candidates, j)
	}
	if len(candidates) == 0 {
		return ReviewJob{}, false, nil
	}
	sort.Slice(candidates, func(i, j int) bool {
		if candidates[i].Priority != candidates[j].Priority {
			return candidates[i].Priority > candidates[j].Priority
		}
		if !candidates[i].CreatedAt.Equal(candidates[j].CreatedAt) {
			return candidates[i].CreatedAt.Before(candidates[j].CreatedAt)
		}
		return candidates[i].ID < candidates[j].ID
	})

	chosen := candidates[0]
	chosen.Status = JobStatusLeased
	chosen.LeaseOwner = workerID
	chosen.LeaseExpiresAt = now.Add(leaseTTL)
	chosen.Attempts++
	chosen.UpdatedAt = now
	s.jobs[chosen.ID] = chosen

	if err := s.persistLocked(); err != nil {
		return ReviewJob{}, false, err
	}
	return chosen, true, nil
}

// RenewLease implements JobStore.
func (s *FileJobStore) RenewLease(ctx context.Context, jobID, workerID string, leaseTTL time.Duration) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if leaseTTL <= 0 {
		leaseTTL = DefaultLeaseTTL
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	j, ok := s.jobs[jobID]
	if !ok {
		return ErrJobNotFound
	}
	if j.Status != JobStatusLeased || j.LeaseOwner != workerID {
		return ErrLeaseLost
	}
	now := s.nowFn().UTC()
	j.LeaseExpiresAt = now.Add(leaseTTL)
	j.UpdatedAt = now
	s.jobs[jobID] = j
	return s.persistLocked()
}

// CompleteJob implements JobStore.
func (s *FileJobStore) CompleteJob(ctx context.Context, jobID, workerID string) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	j, ok := s.jobs[jobID]
	if !ok {
		return ErrJobNotFound
	}
	if j.Status != JobStatusLeased || j.LeaseOwner != workerID {
		return ErrLeaseLost
	}
	now := s.nowFn().UTC()
	j.Status = JobStatusCompleted
	j.LeaseOwner = ""
	j.LeaseExpiresAt = time.Time{}
	j.UpdatedAt = now
	s.jobs[jobID] = j
	return s.persistLocked()
}

// FailJob implements JobStore.
func (s *FileJobStore) FailJob(ctx context.Context, jobID, workerID, reason string, requeue bool) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()

	j, ok := s.jobs[jobID]
	if !ok {
		return ErrJobNotFound
	}
	if j.Status != JobStatusLeased || j.LeaseOwner != workerID {
		return ErrLeaseLost
	}
	now := s.nowFn().UTC()
	j.LastError = reason
	j.LeaseOwner = ""
	j.LeaseExpiresAt = time.Time{}
	if requeue && j.Attempts < j.MaxAttempts {
		j.Status = JobStatusQueued
	} else {
		j.Status = JobStatusFailed
	}
	j.UpdatedAt = now
	s.jobs[jobID] = j
	if err := s.persistLocked(); err != nil {
		return err
	}
	if j.Status == JobStatusQueued {
		s.signal()
	}
	return nil
}

// GetJob implements JobStore.
func (s *FileJobStore) GetJob(ctx context.Context, jobID string) (ReviewJob, bool, error) {
	if err := ctx.Err(); err != nil {
		return ReviewJob{}, false, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.jobs[jobID]
	return j, ok, nil
}

// GetPRState implements JobStore.
func (s *FileJobStore) GetPRState(ctx context.Context, key PRKey) (PRReviewState, bool, error) {
	if err := ctx.Err(); err != nil {
		return PRReviewState{}, false, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	st, ok := s.prStates[key.String()]
	return st, ok, nil
}

// UpsertPRState implements JobStore.
func (s *FileJobStore) UpsertPRState(ctx context.Context, state PRReviewState) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if !state.PRKey().Valid() {
		return errors.New("invalid PRReviewState key")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	state.UpdatedAt = s.nowFn().UTC()
	s.prStates[state.PRKey().String()] = state
	return s.persistLocked()
}

// Stats implements JobStore.
func (s *FileJobStore) Stats(ctx context.Context) (QueueStats, error) {
	if err := ctx.Err(); err != nil {
		return QueueStats{}, err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	var st QueueStats
	for _, j := range s.jobs {
		switch j.Status {
		case JobStatusQueued:
			if j.Lane == LaneBatch {
				st.QueuedBatch++
			} else {
				st.QueuedFlex++
			}
		case JobStatusLeased:
			st.Leased++
		case JobStatusCompleted:
			st.Completed++
		case JobStatusFailed:
			st.Failed++
		case JobStatusSuperseded:
			st.Superseded++
		}
	}
	return st, nil
}
