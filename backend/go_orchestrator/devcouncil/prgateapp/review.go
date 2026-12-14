package prgateapp

import (
	"context"
	"crypto/sha256"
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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// ReviewTierFlex runs synchronous AWS Bedrock Flex tier review (0.75x on-demand).
	ReviewTierFlex = "flex"
	// ReviewTierBatch runs asynchronous AWS Bedrock Batch tier review (0.50x on-demand).
	ReviewTierBatch = "batch"

	// DefaultBatchPollInterval is the default background poll cadence for pending batch jobs.
	DefaultBatchPollInterval = 30 * time.Second
	// DefaultBatchChangedFilesThreshold routes PRs touching at least this many files to batch tier.
	DefaultBatchChangedFilesThreshold = 10
	// DefaultBatchDiffBytesThreshold routes PRs with diffs at least this large to batch tier.
	DefaultBatchDiffBytesThreshold = 16 << 10
	// DefaultReviewMaxSpendNanoUSD is the default hard spend ceiling per PR review ($5).
	DefaultReviewMaxSpendNanoUSD int64 = 5_000_000_000
)

var defaultUrgentLabels = []string{"urgent", "hotfix", "p0"}

// ReviewPolicy controls deterministic dual-tier routing between synchronous
// Bedrock Flex reviews and asynchronous Bedrock Batch reviews.
type ReviewPolicy struct {
	// BatchEnabled must be true to route any PR to Bedrock Batch tier.
	// When false, all PR reviews run on flex tier.
	BatchEnabled bool
	// BatchOnDraft routes draft PRs to batch tier when BatchEnabled is true.
	BatchOnDraft bool
	// ChangedFilesThreshold routes PRs with at least this many changed files
	// to batch tier when BatchEnabled is true (0 disables file-count routing).
	ChangedFilesThreshold int
	// DiffBytesThreshold routes PRs whose estimated diff size meets or exceeds
	// this byte threshold to batch tier when BatchEnabled is true (0 disables).
	DiffBytesThreshold int
	// UrgentLabels lists case-insensitive PR label names that always stay on
	// synchronous flex tier. Empty uses defaultUrgentLabels ("urgent", "hotfix", "p0").
	UrgentLabels []string
	// ForceTier optionally forces "flex" or "batch" (e.g. from repo config)
	// when BatchEnabled is true and no urgent label is present.
	ForceTier string
}

// SelectReviewTier deterministically selects ReviewTierFlex or ReviewTierBatch
// for a pull request based on policy, webhook metadata, static report counts,
// and diff byte size.
func SelectReviewTier(policy ReviewPolicy, ev PullRequestEvent, staticReport prgate.Report, diffBytes int) string {
	if !policy.BatchEnabled {
		return ReviewTierFlex
	}

	urgent := policy.UrgentLabels
	if len(urgent) == 0 {
		urgent = defaultUrgentLabels
	}
	for _, lbl := range ev.PullRequest.Labels {
		name := strings.ToLower(strings.TrimSpace(lbl.Name))
		for _, u := range urgent {
			if name != "" && name == strings.ToLower(strings.TrimSpace(u)) {
				return ReviewTierFlex
			}
		}
	}

	switch strings.ToLower(strings.TrimSpace(policy.ForceTier)) {
	case ReviewTierFlex:
		return ReviewTierFlex
	case ReviewTierBatch:
		return ReviewTierBatch
	}

	if policy.BatchOnDraft && ev.PullRequest.Draft {
		return ReviewTierBatch
	}

	changedFiles := max(staticReport.Summary.ChangedFiles, ev.PullRequest.ChangedFiles)
	if policy.ChangedFilesThreshold > 0 && changedFiles >= policy.ChangedFilesThreshold {
		return ReviewTierBatch
	}

	effectiveDiffBytes := diffBytes
	if effectiveDiffBytes <= 0 {
		// Estimate ~64 bytes per added/deleted line if raw diff bytes are unavailable.
		lines := ev.PullRequest.Additions + ev.PullRequest.Deletions
		if lines > 0 {
			effectiveDiffBytes = lines * 64
		}
	}
	if policy.DiffBytesThreshold > 0 && effectiveDiffBytes >= policy.DiffBytesThreshold {
		return ReviewTierBatch
	}

	return ReviewTierFlex
}

// ReviewRequest carries the validated PR parameters for multi-persona AI review.
type ReviewRequest struct {
	Owner           string
	Repo            string
	CloneURL        string
	InstallToken    string
	BaseSHA         string
	HeadSHA         string
	PullNumber      int
	Private         bool
	Draft           bool
	IsFork          bool
	InferenceTier   string
	MaxSpendNanoUSD int64
}

// ReviewSubmitResult is returned when an asynchronous Bedrock Batch review is accepted.
type ReviewSubmitResult struct {
	JobARN  string
	JobName string
	Status  string
}

// ReviewOutcome is the completed result of either a flex or batch multi-persona PR review.
type ReviewOutcome struct {
	OK              bool
	Summary         string
	BlockingCount   int
	Degraded        bool
	DegradedMessage string
	Annotations     []CheckRunAnnotation
	InferenceTier   string
	SettledNanoUSD  int64
}

// ReviewPollResult is the outcome of polling a pending Bedrock Batch review job.
type ReviewPollResult struct {
	JobARN  string
	Status  string
	Done    bool
	Message string
	Outcome *ReviewOutcome
}

// ReviewClient abstracts Manvi's synchronous (`work.review.pr`) and asynchronous
// (`work.review.pr.batch.submit` / `work.review.pr.batch.poll`) review operations.
type ReviewClient interface {
	ReviewFlex(ctx context.Context, req ReviewRequest) (ReviewOutcome, error)
	SubmitBatchReview(ctx context.Context, req ReviewRequest) (ReviewSubmitResult, error)
	PollBatchReview(ctx context.Context, jobARN string) (ReviewPollResult, error)
}

// PendingBatchJob is the durable local state persisted by prgateapp while an
// AWS Bedrock Batch PR review job is running asynchronously.
type PendingBatchJob struct {
	JobARN            string               `json:"job_arn"`
	JobName           string               `json:"job_name,omitempty"`
	Owner             string               `json:"owner"`
	Repo              string               `json:"repo"`
	PullNumber        int                  `json:"pull_number"`
	InstallationID    int64                `json:"installation_id"`
	BaseSHA           string               `json:"base_sha"`
	HeadSHA           string               `json:"head_sha"`
	CheckRunID        int64                `json:"check_run_id"`
	StaticSummary     string               `json:"static_summary,omitempty"`
	StaticAnnotations []CheckRunAnnotation `json:"static_annotations,omitempty"`
	DeliveryID        string               `json:"delivery_id,omitempty"`
	Superseded        bool                 `json:"superseded,omitempty"`
	CreatedAt         time.Time            `json:"created_at"`
}

func prKey(owner, repo string, pullNumber int) string {
	return fmt.Sprintf("%s/%s#%d", owner, repo, pullNumber)
}

// BatchStateStore persists PendingBatchJob records atomically on disk (when
// dir is non-empty) or in memory so prgateapp restarts resume every pending
// Bedrock Batch job and update its GitHub Check Run.
type BatchStateStore struct {
	mu   sync.Mutex
	dir  string
	jobs map[string]PendingBatchJob
}

// NewBatchStateStore opens or initializes a BatchStateStore. When dir is
// non-empty, existing pending job files are loaded immediately for crash recovery.
func NewBatchStateStore(dir string) (*BatchStateStore, error) {
	s := &BatchStateStore{
		dir:  strings.TrimSpace(dir),
		jobs: make(map[string]PendingBatchJob),
	}
	if s.dir != "" {
		if err := os.MkdirAll(s.dir, 0o700); err != nil {
			return nil, fmt.Errorf("prgateapp: create batch state dir: %w", err)
		}
		if err := s.loadAllLocked(); err != nil {
			return nil, err
		}
	}
	return s, nil
}

func (s *BatchStateStore) pathFor(jobARN string) string {
	sum := sha256.Sum256([]byte(jobARN))
	return filepath.Join(s.dir, "pending-"+hex.EncodeToString(sum[:12])+".json")
}

func (s *BatchStateStore) loadAllLocked() error {
	entries, err := os.ReadDir(s.dir)
	if err != nil {
		return fmt.Errorf("prgateapp: read batch state dir: %w", err)
	}
	for _, entry := range entries {
		if entry.IsDir() || !strings.HasPrefix(entry.Name(), "pending-") || !strings.HasSuffix(entry.Name(), ".json") {
			continue
		}
		raw, err := os.ReadFile(filepath.Join(s.dir, entry.Name()))
		if err != nil {
			return fmt.Errorf("prgateapp: read pending batch job %s: %w", entry.Name(), err)
		}
		var job PendingBatchJob
		if err := json.Unmarshal(raw, &job); err != nil {
			return fmt.Errorf("prgateapp: decode pending batch job %s: %w", entry.Name(), err)
		}
		if strings.TrimSpace(job.JobARN) != "" {
			s.jobs[job.JobARN] = job
		}
	}
	return nil
}

// Save atomically persists job to memory and disk (if configured).
func (s *BatchStateStore) Save(job PendingBatchJob) error {
	if strings.TrimSpace(job.JobARN) == "" {
		return errors.New("prgateapp: pending batch job missing job_arn")
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	if err := s.writeLocked(job); err != nil {
		return err
	}
	s.jobs[job.JobARN] = job
	return nil
}

func (s *BatchStateStore) writeLocked(job PendingBatchJob) error {
	if s.dir == "" {
		return nil
	}
	raw, err := json.MarshalIndent(job, "", "  ")
	if err != nil {
		return fmt.Errorf("prgateapp: marshal pending batch job: %w", err)
	}
	f, err := os.CreateTemp(s.dir, ".pending-*.tmp")
	if err != nil {
		return fmt.Errorf("prgateapp: create temp pending job file: %w", err)
	}
	tmpName := f.Name()
	defer func() { _ = os.Remove(tmpName) }()
	if _, err := f.Write(raw); err != nil {
		_ = f.Close()
		return err
	}
	if err := f.Sync(); err != nil {
		_ = f.Close()
		return err
	}
	if err := f.Close(); err != nil {
		return err
	}
	return os.Rename(tmpName, s.pathFor(job.JobARN))
}

// Delete removes jobARN from memory and disk.
func (s *BatchStateStore) Delete(jobARN string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.jobs, jobARN)
	if s.dir == "" {
		return nil
	}
	if err := os.Remove(s.pathFor(jobARN)); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return nil
}

// MarkSuperseded marks any pending batch jobs for owner/repo#pullNumber whose
// HeadSHA differs from newHeadSHA as superseded so obsolete results never
// overwrite a newer commit's GitHub Check Run.
func (s *BatchStateStore) MarkSuperseded(owner, repo string, pullNumber int, newHeadSHA string) {
	if pullNumber <= 0 {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	for arn, job := range s.jobs {
		if job.Owner == owner && job.Repo == repo && job.PullNumber == pullNumber && job.HeadSHA != newHeadSHA && !job.Superseded {
			job.Superseded = true
			_ = s.writeLocked(job)
			s.jobs[arn] = job
		}
	}
}

// List returns all pending batch jobs ordered by CreatedAt ascending.
func (s *BatchStateStore) List() []PendingBatchJob {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]PendingBatchJob, 0, len(s.jobs))
	for _, job := range s.jobs {
		out = append(out, job)
	}
	sort.Slice(out, func(i, j int) bool {
		if !out[i].CreatedAt.Equal(out[j].CreatedAt) {
			return out[i].CreatedAt.Before(out[j].CreatedAt)
		}
		return out[i].JobARN < out[j].JobARN
	})
	return out
}
