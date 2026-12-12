package prgateapp

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
)

// ReviewJobState models the durable lifecycle of an asynchronous PR review job.
type ReviewJobState string

const (
	JobStateQueued         ReviewJobState = "queued"
	JobStateBatchSubmitted ReviewJobState = "batch_submitted"
	JobStateRendering      ReviewJobState = "rendering"
	JobStateCompleted      ReviewJobState = "completed"
	JobStateSuperseded     ReviewJobState = "superseded"
	JobStateFailed         ReviewJobState = "failed"
)

// IsTerminal reports whether a review job state is final and must not transition
// further or publish additional GitHub comments.
func (s ReviewJobState) IsTerminal() bool {
	switch s {
	case JobStateCompleted, JobStateSuperseded, JobStateFailed:
		return true
	default:
		return false
	}
}

// ErrJobSuperseded is returned when attempting to advance or publish a job that
// has already been superseded by a newer commit on the same pull request.
var ErrJobSuperseded = errors.New("review job has been superseded")

// ErrInvalidTransition is returned on an illegal state-machine transition.
var ErrInvalidTransition = errors.New("invalid review job state transition")

// ReviewJob is the durable state persisted for one asynchronous PR review or
// interactive slash-command job.
//
// SECURITY INVARIANT: GitHub installation tokens are NEVER stored in ReviewJob.
// Workers mint fresh short-lived tokens on demand when reading diffs or
// publishing completed reviews.
type ReviewJob struct {
	ID              string                    `json:"id"`
	DeliveryID      string                    `json:"delivery_id"`
	Owner           string                    `json:"owner"`
	Repo            string                    `json:"repo"`
	PullNumber      int                       `json:"pull_number"`
	InstallationID  int64                     `json:"installation_id"`
	RepositoryID    int64                     `json:"repository_id,omitempty"`
	OwnerID         int64                     `json:"owner_id,omitempty"`
	Private         bool                      `json:"private"`
	Visibility      string                    `json:"visibility,omitempty"`
	BaseSHA         string                    `json:"base_sha,omitempty"`
	HeadSHA         string                    `json:"head_sha,omitempty"`
	Lane            dc.PRReviewLane           `json:"lane"`
	Command         string                    `json:"command,omitempty"`
	CommandArgs     string                    `json:"command_args,omitempty"`
	CommentBody     string                    `json:"comment_body,omitempty"`
	CommentID       int64                     `json:"comment_id,omitempty"`
	State           ReviewJobState            `json:"state"`
	BatchJobID      string                    `json:"batch_job_id,omitempty"`
	ManifestURI     string                    `json:"manifest_uri,omitempty"`
	OutputURI       string                    `json:"output_uri,omitempty"`
	ModelID         string                    `json:"model_id,omitempty"`
	Personas        []modelrouter.PersonaSpec `json:"personas,omitempty"`
	StickyCommentID int64                     `json:"sticky_comment_id,omitempty"`
	ReviewRecordID  string                    `json:"review_record_id,omitempty"`
	Error           string                    `json:"error,omitempty"`
	CreatedAt       time.Time                 `json:"created_at"`
	UpdatedAt       time.Time                 `json:"updated_at"`
}

// ReviewJobStore provides durable persistence for webhook delivery deduplication,
// PR review jobs, supersession, startup recovery, and signed dc.PRReviewRecord
// artifacts.
type ReviewJobStore interface {
	SeenOrRecordDelivery(deliveryID string) (bool, error)
	RemoveDelivery(deliveryID string) error
	EnqueueJob(job ReviewJob) (ReviewJob, error)
	GetJob(jobID string) (ReviewJob, bool, error)
	UpdateJob(jobID string, fn func(*ReviewJob) error) (ReviewJob, error)
	SupersedeOlderJobs(owner, repo string, pullNumber int, newHeadSHA string) ([]string, error)
	ListActiveJobs() ([]ReviewJob, error)
	SavePRReviewRecord(rec dc.PRReviewRecord) error
	GetPRReviewRecord(jobID string) (dc.PRReviewRecord, bool, error)
	ListPRReviewRecords(repository string, pullNumber int) ([]dc.PRReviewRecord, error)
}

type durableStoreState struct {
	Deliveries map[string]time.Time `json:"deliveries"`
	Jobs       map[string]ReviewJob `json:"jobs"`
}

// FileJobStore is a pure-stdlib, crash-safe, file-backed durable ReviewJobStore
// using atomic temp-file + fsync + rename persistence.
type FileJobStore struct {
	mu          sync.Mutex
	dir         string
	statePath   string
	recordsDir  string
	deliveryTTL time.Duration
	now         func() time.Time
	state       durableStoreState
}

// NewFileJobStore opens or initializes a durable FileJobStore in dir, loading
// any existing jobs and delivery IDs so workers can recover across restarts.
func NewFileJobStore(dir string) (*FileJobStore, error) {
	if strings.TrimSpace(dir) == "" {
		return nil, errors.New("job store directory is required")
	}
	recordsDir := filepath.Join(dir, "records")
	if err := os.MkdirAll(recordsDir, 0o700); err != nil {
		return nil, fmt.Errorf("create job store dirs: %w", err)
	}
	s := &FileJobStore{
		dir:         dir,
		statePath:   filepath.Join(dir, "state.json"),
		recordsDir:  recordsDir,
		deliveryTTL: DefaultDeliveryTTL,
		now:         time.Now,
		state: durableStoreState{
			Deliveries: make(map[string]time.Time),
			Jobs:       make(map[string]ReviewJob),
		},
	}
	if err := s.load(); err != nil {
		return nil, err
	}
	return s, nil
}

func (s *FileJobStore) load() error {
	data, err := os.ReadFile(s.statePath)
	if os.IsNotExist(err) {
		return nil
	}
	if err != nil {
		return fmt.Errorf("read job store state: %w", err)
	}
	if len(strings.TrimSpace(string(data))) == 0 {
		return nil
	}
	var parsed durableStoreState
	if err := json.Unmarshal(data, &parsed); err != nil {
		return fmt.Errorf("decode job store state: %w", err)
	}
	if parsed.Deliveries == nil {
		parsed.Deliveries = make(map[string]time.Time)
	}
	if parsed.Jobs == nil {
		parsed.Jobs = make(map[string]ReviewJob)
	}
	s.state = parsed
	return nil
}

func (s *FileJobStore) persistLocked() error {
	data, err := json.MarshalIndent(s.state, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal job store state: %w", err)
	}
	return atomicWriteFile(s.statePath, data, 0o600)
}

func atomicWriteFile(path string, data []byte, perm os.FileMode) error {
	dir := filepath.Dir(path)
	tmp, err := os.CreateTemp(dir, ".tmp-*")
	if err != nil {
		return err
	}
	tmpPath := tmp.Name()
	cleanup := true
	defer func() {
		if cleanup {
			_ = os.Remove(tmpPath)
		}
	}()
	if err := tmp.Chmod(perm); err != nil {
		_ = tmp.Close()
		return err
	}
	if _, err := tmp.Write(data); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Sync(); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpPath, path); err != nil {
		return err
	}
	cleanup = false
	return nil
}

// SeenOrRecordDelivery durably records deliveryID if unseen within TTL.
func (s *FileJobStore) SeenOrRecordDelivery(deliveryID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.now().UTC()
	for id, exp := range s.state.Deliveries {
		if !now.Before(exp) {
			delete(s.state.Deliveries, id)
		}
	}
	if exp, ok := s.state.Deliveries[deliveryID]; ok && now.Before(exp) {
		return true, nil
	}
	s.state.Deliveries[deliveryID] = now.Add(s.deliveryTTL)
	if err := s.persistLocked(); err != nil {
		delete(s.state.Deliveries, deliveryID)
		return false, err
	}
	return false, nil
}

// RemoveDelivery clears deliveryID so transient upstream failures can retry.
func (s *FileJobStore) RemoveDelivery(deliveryID string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, ok := s.state.Deliveries[deliveryID]; !ok {
		return nil
	}
	delete(s.state.Deliveries, deliveryID)
	return s.persistLocked()
}

// EnqueueJob persists a new ReviewJob in `queued` state.
func (s *FileJobStore) EnqueueJob(job ReviewJob) (ReviewJob, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.now().UTC()
	if strings.TrimSpace(job.ID) == "" {
		job.ID = newJobID()
	}
	if job.State == "" {
		job.State = JobStateQueued
	}
	if job.State != JobStateQueued {
		return ReviewJob{}, fmt.Errorf("%w: new job must start in queued state, got %q", ErrInvalidTransition, job.State)
	}
	job.CreatedAt = now
	job.UpdatedAt = now
	s.state.Jobs[job.ID] = job
	if err := s.persistLocked(); err != nil {
		delete(s.state.Jobs, job.ID)
		return ReviewJob{}, err
	}
	return job, nil
}

// GetJob retrieves a persisted job by ID.
func (s *FileJobStore) GetJob(jobID string) (ReviewJob, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	j, ok := s.state.Jobs[jobID]
	return j, ok, nil
}

// UpdateJob atomically mutates and persists a job while enforcing valid state
// machine transitions.
func (s *FileJobStore) UpdateJob(jobID string, fn func(*ReviewJob) error) (ReviewJob, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	cur, ok := s.state.Jobs[jobID]
	if !ok {
		return ReviewJob{}, fmt.Errorf("review job %q not found", jobID)
	}
	if cur.State == JobStateSuperseded {
		return cur, ErrJobSuperseded
	}
	next := cur
	if err := fn(&next); err != nil {
		return cur, err
	}
	if !isValidTransition(cur.State, next.State) {
		return cur, fmt.Errorf("%w: %s -> %s", ErrInvalidTransition, cur.State, next.State)
	}
	next.UpdatedAt = s.now().UTC()
	s.state.Jobs[jobID] = next
	if err := s.persistLocked(); err != nil {
		s.state.Jobs[jobID] = cur
		return cur, err
	}
	return next, nil
}

// SupersedeOlderJobs atomically marks all non-terminal batch jobs for
// (owner, repo, pullNumber) whose head_sha differs from newHeadSHA as
// `superseded`.
func (s *FileJobStore) SupersedeOlderJobs(owner, repo string, pullNumber int, newHeadSHA string) ([]string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	now := s.now().UTC()
	var superseded []string
	for id, job := range s.state.Jobs {
		if job.Lane != dc.PRReviewLaneBatch {
			continue
		}
		if job.Owner == owner && job.Repo == repo && job.PullNumber == pullNumber &&
			!job.State.IsTerminal() && job.HeadSHA != newHeadSHA {
			job.State = JobStateSuperseded
			job.UpdatedAt = now
			s.state.Jobs[id] = job
			superseded = append(superseded, id)
		}
	}
	if len(superseded) == 0 {
		return nil, nil
	}
	sort.Strings(superseded)
	if err := s.persistLocked(); err != nil {
		return nil, err
	}
	return superseded, nil
}

// ListActiveJobs returns all jobs in non-terminal states (`queued`,
// `batch_submitted`, `rendering`) ordered by creation time for startup recovery.
func (s *FileJobStore) ListActiveJobs() ([]ReviewJob, error) {
	s.mu.Lock()
	defer s.mu.Unlock()

	var out []ReviewJob
	for _, job := range s.state.Jobs {
		if !job.State.IsTerminal() {
			out = append(out, job)
		}
	}
	sort.Slice(out, func(i, j int) bool {
		if out[i].CreatedAt.Equal(out[j].CreatedAt) {
			return out[i].ID < out[j].ID
		}
		return out[i].CreatedAt.Before(out[j].CreatedAt)
	})
	return out, nil
}

// SavePRReviewRecord validates and durably persists a signed dc.PRReviewRecord.
func (s *FileJobStore) SavePRReviewRecord(rec dc.PRReviewRecord) error {
	if err := rec.Validate(); err != nil {
		return fmt.Errorf("invalid pr review record: %w", err)
	}
	data, err := json.MarshalIndent(rec, "", "  ")
	if err != nil {
		return err
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	path := filepath.Join(s.recordsDir, safeRecordFilename(rec.JobID)+".json")
	return atomicWriteFile(path, append(data, '\n'), 0o600)
}

// GetPRReviewRecord loads and validates a persisted dc.PRReviewRecord by jobID.
func (s *FileJobStore) GetPRReviewRecord(jobID string) (dc.PRReviewRecord, bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	path := filepath.Join(s.recordsDir, safeRecordFilename(jobID)+".json")
	data, err := os.ReadFile(path)
	if os.IsNotExist(err) {
		return dc.PRReviewRecord{}, false, nil
	}
	if err != nil {
		return dc.PRReviewRecord{}, false, err
	}
	rec, err := dc.DecodePRReviewRecord(data)
	if err != nil {
		return dc.PRReviewRecord{}, false, err
	}
	return rec, true, nil
}

// ListPRReviewRecords returns all valid persisted dc.PRReviewRecord artifacts
// matching repository and pullNumber (or all records if repository is empty).
func (s *FileJobStore) ListPRReviewRecords(repository string, pullNumber int) ([]dc.PRReviewRecord, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	entries, err := os.ReadDir(s.recordsDir)
	if err != nil {
		return nil, err
	}
	var out []dc.PRReviewRecord
	for _, e := range entries {
		if e.IsDir() || !strings.HasSuffix(e.Name(), ".json") {
			continue
		}
		data, err := os.ReadFile(filepath.Join(s.recordsDir, e.Name()))
		if err != nil {
			return nil, err
		}
		rec, err := dc.DecodePRReviewRecord(data)
		if err != nil {
			return nil, err
		}
		if repository != "" && rec.Repository != repository {
			continue
		}
		if pullNumber > 0 && rec.PullNumber != pullNumber {
			continue
		}
		out = append(out, rec)
	}
	return out, nil
}

func isValidTransition(from, to ReviewJobState) bool {
	if from == to {
		return true
	}
	if from.IsTerminal() {
		return false
	}
	switch from {
	case JobStateQueued:
		return to == JobStateBatchSubmitted || to == JobStateRendering || to == JobStateSuperseded || to == JobStateFailed
	case JobStateBatchSubmitted:
		return to == JobStateRendering || to == JobStateSuperseded || to == JobStateFailed
	case JobStateRendering:
		return to == JobStateCompleted || to == JobStateSuperseded || to == JobStateFailed
	default:
		return false
	}
}

func newJobID() string {
	var b [8]byte
	_, _ = rand.Read(b[:])
	return "job-" + hex.EncodeToString(b[:])
}

func safeRecordFilename(jobID string) string {
	var b strings.Builder
	for _, r := range jobID {
		if (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || (r >= '0' && r <= '9') || r == '-' || r == '_' {
			b.WriteRune(r)
		} else {
			b.WriteByte('_')
		}
	}
	if b.Len() == 0 {
		return "record"
	}
	return b.String()
}
