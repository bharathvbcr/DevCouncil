package prgateapp

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

const (
	// DefaultBatchFlushInterval is the default coalescing window before flushing
	// queued PR persona prompts into a Bedrock Batch job.
	DefaultBatchFlushInterval = 2 * time.Minute
	// DefaultBatchMaxRecords is the default persona-record threshold that
	// triggers an immediate Bedrock Batch flush for a model/tenant group.
	DefaultBatchMaxRecords = 100
	// DefaultBatchPollInterval is how often active Bedrock Batch jobs are polled.
	DefaultBatchPollInterval = 30 * time.Second
	// DefaultBatchModel is the default AWS Bedrock model ID for batch reviews.
	DefaultBatchModel = "global.anthropic.claude-sonnet-4-6"
	// DefaultBatchBudgetNanoUSD is the default per-PR spend ceiling ($1.00).
	DefaultBatchBudgetNanoUSD = 1_000_000_000
	// DefaultBatchPersonaCount is the minimum independent reviewer count per PR.
	DefaultBatchPersonaCount = dc.MinIndependentReviewers
)

// BatchRecordKey is the parsed composite identifier for one persona prompt in
// a coalesced multi-PR Bedrock Batch JSONL job:
//
//	{owner}/{repo}#{pull_number}:{head_sha}:{persona_id}
type BatchRecordKey struct {
	Owner      string
	Repo       string
	Repository string
	PullNumber int
	HeadSHA    string
	PersonaID  string
}

// FormatBatchRecordID formats `{owner}/{repo}#{pull_number}:{head_sha}:{persona_id}`.
func FormatBatchRecordID(owner, repo string, pullNumber int, headSHA, personaID string) (string, error) {
	owner = strings.TrimSpace(owner)
	repo = strings.TrimSpace(repo)
	personaID = strings.TrimSpace(personaID)
	if owner == "" || repo == "" || strings.ContainsAny(owner+repo, "/#:") {
		return "", fmt.Errorf("invalid owner/repo %q/%q", owner, repo)
	}
	if pullNumber <= 0 {
		return "", fmt.Errorf("pull_number must be positive (got %d)", pullNumber)
	}
	if !gitrev.IsSHA40(headSHA) {
		return "", fmt.Errorf("head_sha %q must be a 40-hex commit SHA", headSHA)
	}
	if personaID == "" {
		return "", errors.New("persona_id is required")
	}
	return fmt.Sprintf("%s/%s#%d:%s:%s", owner, repo, pullNumber, headSHA, personaID), nil
}

// ParseBatchRecordID parses a composite RecordID produced by FormatBatchRecordID.
func ParseBatchRecordID(recordID string) (BatchRecordKey, error) {
	repoPart, rest, ok := strings.Cut(strings.TrimSpace(recordID), "#")
	if !ok || repoPart == "" || rest == "" {
		return BatchRecordKey{}, fmt.Errorf("malformed batch record_id %q", recordID)
	}
	owner, repo, ok := splitOwnerRepo(repoPart)
	if !ok {
		return BatchRecordKey{}, fmt.Errorf("malformed batch record_id %q: invalid owner/repo", recordID)
	}
	parts := strings.SplitN(rest, ":", 3)
	if len(parts) != 3 {
		return BatchRecordKey{}, fmt.Errorf("malformed batch record_id %q: expected pull_number:head_sha:persona_id", recordID)
	}
	prNum, err := strconv.Atoi(parts[0])
	if err != nil || prNum <= 0 {
		return BatchRecordKey{}, fmt.Errorf("malformed batch record_id %q: invalid pull_number", recordID)
	}
	if !gitrev.IsSHA40(parts[1]) {
		return BatchRecordKey{}, fmt.Errorf("malformed batch record_id %q: invalid head_sha", recordID)
	}
	personaID := strings.TrimSpace(parts[2])
	if personaID == "" {
		return BatchRecordKey{}, fmt.Errorf("malformed batch record_id %q: empty persona_id", recordID)
	}
	return BatchRecordKey{
		Owner:      owner,
		Repo:       repo,
		Repository: owner + "/" + repo,
		PullNumber: prNum,
		HeadSHA:    parts[1],
		PersonaID:  personaID,
	}, nil
}

// ReviewPersonaSpec mirrors Manvi's PRReviewPersona wire shape.
type ReviewPersonaSpec struct {
	ID            string `json:"id"`
	Persona       string `json:"persona"`
	SystemPrompt  string `json:"system_prompt,omitempty"`
	Model         string `json:"model,omitempty"`
	InferenceTier string `json:"inference_tier,omitempty"`
	MaxTokens     int    `json:"max_tokens,omitempty"`
}

// ReviewBudgetEnvelope mirrors Manvi's PRReviewBudgetEnvelope wire shape.
type ReviewBudgetEnvelope struct {
	MaxSpendNanoUSD int64  `json:"max_spend_nano_usd"`
	LedgerPath      string `json:"ledger_path,omitempty"`
	RunID           string `json:"run_id,omitempty"`
}

// ReviewBudgetSummary mirrors Manvi's PRReviewBudgetSummary wire shape.
type ReviewBudgetSummary struct {
	CeilingNanoUSD  int64  `json:"ceiling_nano_usd"`
	SettledNanoUSD  int64  `json:"settled_nano_usd"`
	RetainedNanoUSD int64  `json:"retained_nano_usd,omitempty"`
	SettledCalls    int64  `json:"settled_calls"`
	InputTokens     int    `json:"input_tokens"`
	OutputTokens    int    `json:"output_tokens"`
	InferenceTier   string `json:"inference_tier"`
}

// ReviewInlineComment mirrors Manvi's PRInlineComment wire shape.
type ReviewInlineComment struct {
	Path     string `json:"path"`
	Line     int    `json:"line"`
	Side     string `json:"side,omitempty"`
	Severity string `json:"severity"`
	Persona  string `json:"persona"`
	Body     string `json:"body"`
}

// AgenticReviewResult mirrors Manvi's PRReviewResult wire shape.
type AgenticReviewResult struct {
	OK               bool                  `json:"ok"`
	ReviewRecord     dc.ReviewRecord       `json:"review_record"`
	SigningPublicKey string                `json:"signing_public_key,omitempty"`
	Comments         []ReviewInlineComment `json:"comments,omitempty"`
	Summary          string                `json:"summary"`
	ReviewedHeadSHA  string                `json:"reviewed_head_sha"`
	FilesReviewed    []string              `json:"files_reviewed,omitempty"`
	FilesSkipped     []string              `json:"files_skipped,omitempty"`
	Budget           ReviewBudgetSummary   `json:"budget"`
}

// PRBatchOutcome mirrors Manvi's PRBatchItemOutcome wire shape.
type PRBatchOutcome struct {
	Repository string               `json:"repository"`
	PullNumber int                  `json:"pull_number"`
	HeadSHA    string               `json:"head_sha"`
	OK         bool                 `json:"ok"`
	Error      string               `json:"error,omitempty"`
	Result     *AgenticReviewResult `json:"result,omitempty"`
}

// BatchWorkerConfig carries S3/IAM/StateDir parameters forwarded to Manvi.
type BatchWorkerConfig struct {
	Region          string `json:"region,omitempty"`
	BedrockEndpoint string `json:"bedrock_endpoint,omitempty"`
	S3Endpoint      string `json:"s3_endpoint,omitempty"`
	Bucket          string `json:"bucket,omitempty"`
	InputPrefix     string `json:"input_prefix,omitempty"`
	OutputPrefix    string `json:"output_prefix,omitempty"`
	RoleARN         string `json:"role_arn,omitempty"`
	StateDir        string `json:"state_dir,omitempty"`
}

// BatchQueueEntry is one durable PR review waiting to be flushed into a
// coalesced Bedrock Batch job.
type BatchQueueEntry struct {
	Owner           string              `json:"owner"`
	Repo            string              `json:"repo"`
	PullNumber      int                 `json:"pull_number"`
	BaseSHA         string              `json:"base_sha"`
	HeadSHA         string              `json:"head_sha"`
	InstallationID  int64               `json:"installation_id"`
	CheckRunID      int64               `json:"check_run_id,omitempty"`
	CheckoutPath    string              `json:"checkout_path,omitempty"`
	Model           string              `json:"model"`
	BillingScope    string              `json:"billing_scope"`
	S3Prefix        string              `json:"s3_prefix,omitempty"`
	LedgerPath      string              `json:"ledger_path,omitempty"`
	MaxSpendNanoUSD int64               `json:"max_spend_nano_usd"`
	Private         bool                `json:"private"`
	Personas        []ReviewPersonaSpec `json:"personas,omitempty"`
	EnqueuedAt      time.Time           `json:"enqueued_at"`
}

// PRKey returns `{owner}/{repo}#{pull_number}`.
func (e BatchQueueEntry) PRKey() string {
	return fmt.Sprintf("%s/%s#%d", e.Owner, e.Repo, e.PullNumber)
}

// RecordCount returns how many Bedrock Batch JSONL records this PR contributes.
func (e BatchQueueEntry) RecordCount() int {
	if len(e.Personas) > 0 {
		return len(e.Personas)
	}
	return DefaultBatchPersonaCount
}

// BatchGroupKey isolates batch jobs by Bedrock model ID, billing/ledger scope,
// and S3 prefix so private repositories never mix across tenants/organizations.
type BatchGroupKey struct {
	Model        string `json:"model"`
	BillingScope string `json:"billing_scope"`
	S3Prefix     string `json:"s3_prefix"`
}

func (k BatchGroupKey) String() string {
	return k.Model + "|" + k.BillingScope + "|" + k.S3Prefix
}

func groupKeyForEntry(e BatchQueueEntry) BatchGroupKey {
	model := strings.TrimSpace(e.Model)
	if model == "" {
		model = DefaultBatchModel
	}
	scope := strings.TrimSpace(e.BillingScope)
	if scope == "" {
		if e.Private {
			scope = "private:" + e.Owner
		} else {
			scope = "public"
		}
	}
	prefix := strings.Trim(strings.TrimSpace(e.S3Prefix), "/")
	if prefix == "" {
		if e.Private {
			prefix = path.Join("tenants", e.Owner)
		} else {
			prefix = "public"
		}
	}
	return BatchGroupKey{
		Model:        model,
		BillingScope: scope,
		S3Prefix:     prefix,
	}
}

// ActiveBatchJob is a durable manifest for an in-flight Bedrock Batch job.
type ActiveBatchJob struct {
	JobARN       string            `json:"job_arn"`
	JobName      string            `json:"job_name"`
	Model        string            `json:"model"`
	BillingScope string            `json:"billing_scope"`
	S3Prefix     string            `json:"s3_prefix"`
	Entries      []BatchQueueEntry `json:"entries"`
	SubmittedAt  time.Time         `json:"submitted_at"`
}

// BatchSubmitRequest is sent from BatchAggregator to Manvi (`work.review.pr.batch.submit`).
type BatchSubmitRequest struct {
	JobName string            `json:"job_name"`
	Model   string            `json:"model"`
	Batch   BatchWorkerConfig `json:"batch"`
	Entries []BatchQueueEntry `json:"entries"`
}

// BatchSubmitResponse is returned by BatchReviewer.SubmitBatch.
type BatchSubmitResponse struct {
	JobARN      string           `json:"job_arn"`
	JobName     string           `json:"job_name"`
	Model       string           `json:"model"`
	Status      string           `json:"status"`
	RecordCount int              `json:"record_count"`
	PRCount     int              `json:"pr_count"`
	AcceptedPRs []string         `json:"accepted_prs"`
	RejectedPRs []PRBatchOutcome `json:"rejected_prs,omitempty"`
}

// BatchPollRequest is sent to Manvi (`work.review.pr.batch.poll`).
type BatchPollRequest struct {
	JobARN string            `json:"job_arn"`
	Batch  BatchWorkerConfig `json:"batch"`
}

// BatchResumeRequest is sent to Manvi (`work.review.pr.batch.resume`).
type BatchResumeRequest struct {
	Batch BatchWorkerConfig `json:"batch"`
}

// BatchPollResponse is returned by BatchReviewer.PollBatch / ResumePending.
type BatchPollResponse struct {
	JobARN    string           `json:"job_arn"`
	JobName   string           `json:"job_name"`
	Model     string           `json:"model"`
	Status    string           `json:"status"`
	Message   string           `json:"message,omitempty"`
	Done      bool             `json:"done"`
	PRResults []PRBatchOutcome `json:"pr_results,omitempty"`
}

// BatchReviewer abstracts Manvi's `work.review.pr.batch.*` serve operations.
type BatchReviewer interface {
	SubmitBatch(ctx context.Context, req BatchSubmitRequest) (BatchSubmitResponse, error)
	PollBatch(ctx context.Context, req BatchPollRequest) (BatchPollResponse, error)
	ResumePending(ctx context.Context, req BatchResumeRequest) ([]BatchPollResponse, error)
}

// FlexReviewRequest is sent to Manvi (`work.review.pr`) for synchronous flex
// tier execution triggered by interactive `/review` slash commands.
type FlexReviewRequest struct {
	Owner           string              `json:"owner"`
	Repo            string              `json:"repo"`
	PullNumber      int                 `json:"pull_number"`
	BaseSHA         string              `json:"base_sha"`
	HeadSHA         string              `json:"head_sha"`
	CheckoutPath    string              `json:"checkout_path"`
	Model           string              `json:"model,omitempty"`
	LedgerPath      string              `json:"ledger_path,omitempty"`
	MaxSpendNanoUSD int64               `json:"max_spend_nano_usd"`
	Personas        []ReviewPersonaSpec `json:"personas,omitempty"`
}

// FlexReviewer abstracts Manvi's synchronous `work.review.pr` (flex tier) op.
type FlexReviewer interface {
	ReviewPRFlex(ctx context.Context, req FlexReviewRequest) (AgenticReviewResult, error)
}

// BatchAggregatorConfig configures a durable pure-Go multi-PR batch aggregator.
type BatchAggregatorConfig struct {
	StateDir               string
	FlushInterval          time.Duration
	MaxRecords             int
	PollInterval           time.Duration
	Region                 string
	Bucket                 string
	InputPrefix            string
	OutputPrefix           string
	RoleARN                string
	DefaultModel           string
	DefaultMaxSpendNanoUSD int64
	GitHub                 GitHubClient
	Reviewer               BatchReviewer
	Now                    func() time.Time
}

type persistedQueueState struct {
	Entries       []BatchQueueEntry `json:"entries"`
	LatestHeadSHA map[string]string `json:"latest_head_sha,omitempty"`
	Superseded    map[string]bool   `json:"superseded,omitempty"`
}

type persistedActiveJobs struct {
	Jobs []ActiveBatchJob `json:"jobs"`
}

// BatchAggregator buffers eligible PR persona review entries durably on disk,
// groups them by Bedrock model ID and tenant/billing scope, flushes them into
// coalesced Bedrock Batch jobs on timer expiry or record-count threshold, and
// demultiplexes completed outputs back to each PR's GitHub Check Run.
type BatchAggregator struct {
	cfg           BatchAggregatorConfig
	now           func() time.Time
	flushInterval time.Duration
	maxRecords    int
	pollInterval  time.Duration
	defaultModel  string
	defaultBudget int64

	mu            sync.Mutex
	entries       []BatchQueueEntry
	latestHeadSHA map[string]string // prKey -> latest observed headSHA
	superseded    map[string]bool   // "prKey:headSHA" -> true (superseded by /review or newer push)
	activeJobs    map[string]ActiveBatchJob

	stopOnce sync.Once
	stopCh   chan struct{}
	wg       sync.WaitGroup
}

// NewBatchAggregator creates a durable BatchAggregator backed by cfg.StateDir
// and restores any persisted unflushed queue entries and active batch jobs.
func NewBatchAggregator(cfg BatchAggregatorConfig) (*BatchAggregator, error) {
	stateDir := strings.TrimSpace(cfg.StateDir)
	if stateDir == "" {
		return nil, errors.New("prgateapp: batch state directory is required")
	}
	if err := os.MkdirAll(stateDir, 0o700); err != nil {
		return nil, fmt.Errorf("prgateapp: create batch state dir: %w", err)
	}
	flushInterval := cfg.FlushInterval
	if flushInterval <= 0 {
		flushInterval = DefaultBatchFlushInterval
	}
	maxRecords := cfg.MaxRecords
	if maxRecords <= 0 {
		maxRecords = DefaultBatchMaxRecords
	}
	pollInterval := cfg.PollInterval
	if pollInterval <= 0 {
		pollInterval = DefaultBatchPollInterval
	}
	defaultModel := strings.TrimSpace(cfg.DefaultModel)
	if defaultModel == "" {
		defaultModel = DefaultBatchModel
	}
	defaultBudget := cfg.DefaultMaxSpendNanoUSD
	if defaultBudget <= 0 {
		defaultBudget = DefaultBatchBudgetNanoUSD
	}
	nowFn := cfg.Now
	if nowFn == nil {
		nowFn = func() time.Time { return time.Now().UTC() }
	}

	agg := &BatchAggregator{
		cfg:           cfg,
		now:           nowFn,
		flushInterval: flushInterval,
		maxRecords:    maxRecords,
		pollInterval:  pollInterval,
		defaultModel:  defaultModel,
		defaultBudget: defaultBudget,
		latestHeadSHA: make(map[string]string),
		superseded:    make(map[string]bool),
		activeJobs:    make(map[string]ActiveBatchJob),
		stopCh:        make(chan struct{}),
	}
	if err := agg.loadState(); err != nil {
		return nil, err
	}
	return agg, nil
}

func (a *BatchAggregator) queuePath() string {
	return filepath.Join(a.cfg.StateDir, "queue.json")
}

func (a *BatchAggregator) activeJobsPath() string {
	return filepath.Join(a.cfg.StateDir, "active_jobs.json")
}

func (a *BatchAggregator) loadState() error {
	if raw, err := os.ReadFile(a.queuePath()); err == nil {
		var qs persistedQueueState
		if err := json.Unmarshal(raw, &qs); err != nil {
			return fmt.Errorf("prgateapp: decode batch queue state: %w", err)
		}
		a.entries = qs.Entries
		if qs.LatestHeadSHA != nil {
			a.latestHeadSHA = qs.LatestHeadSHA
		}
		if qs.Superseded != nil {
			a.superseded = qs.Superseded
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("prgateapp: read batch queue state: %w", err)
	}

	if raw, err := os.ReadFile(a.activeJobsPath()); err == nil {
		var aj persistedActiveJobs
		if err := json.Unmarshal(raw, &aj); err != nil {
			return fmt.Errorf("prgateapp: decode active batch jobs: %w", err)
		}
		for _, job := range aj.Jobs {
			if strings.TrimSpace(job.JobARN) != "" {
				a.activeJobs[job.JobARN] = job
			}
		}
	} else if !errors.Is(err, os.ErrNotExist) {
		return fmt.Errorf("prgateapp: read active batch jobs: %w", err)
	}
	return nil
}

func (a *BatchAggregator) saveQueueLocked() error {
	return atomicWriteJSON(a.cfg.StateDir, a.queuePath(), persistedQueueState{
		Entries:       a.entries,
		LatestHeadSHA: a.latestHeadSHA,
		Superseded:    a.superseded,
	})
}

func (a *BatchAggregator) saveActiveJobsLocked() error {
	jobs := make([]ActiveBatchJob, 0, len(a.activeJobs))
	for _, j := range a.activeJobs {
		jobs = append(jobs, j)
	}
	sort.Slice(jobs, func(i, j int) bool {
		if !jobs[i].SubmittedAt.Equal(jobs[j].SubmittedAt) {
			return jobs[i].SubmittedAt.Before(jobs[j].SubmittedAt)
		}
		return jobs[i].JobARN < jobs[j].JobARN
	})
	return atomicWriteJSON(a.cfg.StateDir, a.activeJobsPath(), persistedActiveJobs{Jobs: jobs})
}

// Start launches background flush and poll loops and resumes any persisted
// pending Bedrock Batch jobs from disk.
func (a *BatchAggregator) Start(ctx context.Context) {
	a.wg.Add(1)
	go func() {
		defer a.wg.Done()
		// Resume any pending batch jobs from before a restart immediately.
		_, _ = a.ResumePending(ctx)

		flushTicker := time.NewTicker(max(a.flushInterval/4, 50*time.Millisecond))
		pollTicker := time.NewTicker(a.pollInterval)
		defer flushTicker.Stop()
		defer pollTicker.Stop()

		for {
			select {
			case <-ctx.Done():
				return
			case <-a.stopCh:
				return
			case <-flushTicker.C:
				_, _ = a.FlushDue(ctx)
			case <-pollTicker.C:
				_, _ = a.PollActiveJobs(ctx)
			}
		}
	}()
}

// Stop terminates background loops cleanly.
func (a *BatchAggregator) Stop() {
	a.stopOnce.Do(func() {
		close(a.stopCh)
	})
	a.wg.Wait()
}

// PendingCount returns the number of unflushed PR entries currently buffered.
func (a *BatchAggregator) PendingCount() int {
	a.mu.Lock()
	defer a.mu.Unlock()
	return len(a.entries)
}

// ActiveJobCount returns the number of in-flight Bedrock Batch jobs tracked.
func (a *BatchAggregator) ActiveJobCount() int {
	a.mu.Lock()
	defer a.mu.Unlock()
	return len(a.activeJobs)
}

// Enqueue persists a PR entry into the durable batch queue, superseding any
// older queued head SHA for the same PR. If the entry's (model, billing_scope,
// s3_prefix) bucket reaches MaxRecords, it immediately flushes that bucket.
func (a *BatchAggregator) Enqueue(ctx context.Context, entry BatchQueueEntry) (flushed bool, err error) {
	if strings.TrimSpace(entry.Owner) == "" || strings.TrimSpace(entry.Repo) == "" || entry.PullNumber <= 0 {
		return false, errors.New("prgateapp: invalid batch queue entry repository or pull_number")
	}
	if !gitrev.IsSHA40(entry.BaseSHA) || !gitrev.IsSHA40(entry.HeadSHA) {
		return false, errors.New("prgateapp: batch queue entry requires 40-hex base_sha and head_sha")
	}
	if strings.TrimSpace(entry.Model) == "" {
		entry.Model = a.defaultModel
	}
	if entry.MaxSpendNanoUSD <= 0 {
		entry.MaxSpendNanoUSD = a.defaultBudget
	}
	if entry.EnqueuedAt.IsZero() {
		entry.EnqueuedAt = a.now().UTC()
	}
	gk := groupKeyForEntry(entry)
	entry.Model = gk.Model
	entry.BillingScope = gk.BillingScope
	entry.S3Prefix = gk.S3Prefix

	prKey := entry.PRKey()
	entryKey := prKey + ":" + entry.HeadSHA

	a.mu.Lock()
	// Supersede any older queued entry for the same PR.
	if prevSHA, ok := a.latestHeadSHA[prKey]; ok && prevSHA != entry.HeadSHA {
		a.superseded[prKey+":"+prevSHA] = true
	}
	a.latestHeadSHA[prKey] = entry.HeadSHA
	delete(a.superseded, entryKey)

	kept := a.entries[:0]
	for _, existing := range a.entries {
		if existing.PRKey() == prKey {
			continue
		}
		kept = append(kept, existing)
	}
	a.entries = append(kept, entry)
	if err := a.saveQueueLocked(); err != nil {
		a.mu.Unlock()
		return false, err
	}

	groupRecords := 0
	for _, e := range a.entries {
		if groupKeyForEntry(e) == gk {
			groupRecords += e.RecordCount()
		}
	}
	shouldFlush := groupRecords >= a.maxRecords
	a.mu.Unlock()

	if shouldFlush {
		jobs, flushErr := a.flushGroup(ctx, gk)
		if flushErr != nil {
			return false, flushErr
		}
		return len(jobs) > 0, nil
	}
	return false, nil
}

// Supersede dequeues any pending batch entry matching `owner/repo#pullNumber`
// (and marks `headSHA` as superseded if provided) so interactive `/review`
// commands or newer commits never have stale batch Check Runs posted later.
func (a *BatchAggregator) Supersede(owner, repo string, pullNumber int, headSHA string) error {
	prKey := fmt.Sprintf("%s/%s#%d", owner, repo, pullNumber)

	a.mu.Lock()
	defer a.mu.Unlock()

	if headSHA != "" {
		a.superseded[prKey+":"+headSHA] = true
		a.latestHeadSHA[prKey] = headSHA
	} else if prev, ok := a.latestHeadSHA[prKey]; ok && prev != "" {
		a.superseded[prKey+":"+prev] = true
	}

	kept := a.entries[:0]
	for _, e := range a.entries {
		if e.PRKey() == prKey && (headSHA == "" || e.HeadSHA == headSHA) {
			a.superseded[prKey+":"+e.HeadSHA] = true
			continue
		}
		kept = append(kept, e)
	}
	a.entries = kept
	return a.saveQueueLocked()
}

// IsSuperseded reports whether a PR entry at headSHA has been superseded by an
// interactive `/review` override or a newer commit SHA.
func (a *BatchAggregator) IsSuperseded(owner, repo string, pullNumber int, headSHA string) bool {
	prKey := fmt.Sprintf("%s/%s#%d", owner, repo, pullNumber)
	a.mu.Lock()
	defer a.mu.Unlock()
	if a.superseded[prKey+":"+headSHA] {
		return true
	}
	if latest, ok := a.latestHeadSHA[prKey]; ok && latest != "" && latest != headSHA {
		return true
	}
	return false
}

// FlushDue flushes every model/billing-scope group whose oldest queued entry
// has waited at least FlushInterval or whose record count reached MaxRecords.
func (a *BatchAggregator) FlushDue(ctx context.Context) ([]ActiveBatchJob, error) {
	now := a.now().UTC()
	a.mu.Lock()
	dueGroups := make(map[BatchGroupKey]bool)
	groupRecords := make(map[BatchGroupKey]int)
	for _, e := range a.entries {
		gk := groupKeyForEntry(e)
		groupRecords[gk] += e.RecordCount()
		if now.Sub(e.EnqueuedAt) >= a.flushInterval {
			dueGroups[gk] = true
		}
	}
	for gk, count := range groupRecords {
		if count >= a.maxRecords {
			dueGroups[gk] = true
		}
	}
	keys := make([]BatchGroupKey, 0, len(dueGroups))
	for gk := range dueGroups {
		keys = append(keys, gk)
	}
	a.mu.Unlock()

	sort.Slice(keys, func(i, j int) bool { return keys[i].String() < keys[j].String() })
	var submitted []ActiveBatchJob
	for _, gk := range keys {
		jobs, err := a.flushGroup(ctx, gk)
		if err != nil {
			return submitted, err
		}
		submitted = append(submitted, jobs...)
	}
	return submitted, nil
}

// FlushAll immediately flushes all queued groups regardless of FlushInterval.
func (a *BatchAggregator) FlushAll(ctx context.Context) ([]ActiveBatchJob, error) {
	a.mu.Lock()
	seen := make(map[BatchGroupKey]bool)
	for _, e := range a.entries {
		seen[groupKeyForEntry(e)] = true
	}
	keys := make([]BatchGroupKey, 0, len(seen))
	for gk := range seen {
		keys = append(keys, gk)
	}
	a.mu.Unlock()

	sort.Slice(keys, func(i, j int) bool { return keys[i].String() < keys[j].String() })
	var submitted []ActiveBatchJob
	for _, gk := range keys {
		jobs, err := a.flushGroup(ctx, gk)
		if err != nil {
			return submitted, err
		}
		submitted = append(submitted, jobs...)
	}
	return submitted, nil
}

func (a *BatchAggregator) flushGroup(ctx context.Context, gk BatchGroupKey) ([]ActiveBatchJob, error) {
	if a.cfg.Reviewer == nil {
		return nil, errors.New("prgateapp: batch reviewer is not configured")
	}

	a.mu.Lock()
	var selected []BatchQueueEntry
	selectedRecords := 0
	for _, e := range a.entries {
		if groupKeyForEntry(e) != gk {
			continue
		}
		if len(selected) > 0 && selectedRecords+e.RecordCount() > a.maxRecords {
			break
		}
		selected = append(selected, e)
		selectedRecords += e.RecordCount()
	}
	a.mu.Unlock()

	if len(selected) == 0 {
		return nil, nil
	}

	jobName := fmt.Sprintf("dc-batch-%d", a.now().UTC().UnixNano())
	inPrefix := strings.Trim(path.Join(strings.Trim(a.cfg.InputPrefix, "/"), gk.S3Prefix), "/")
	outPrefix := strings.Trim(path.Join(strings.Trim(a.cfg.OutputPrefix, "/"), gk.S3Prefix), "/")

	subResp, err := a.cfg.Reviewer.SubmitBatch(ctx, BatchSubmitRequest{
		JobName: jobName,
		Model:   gk.Model,
		Batch: BatchWorkerConfig{
			Region:       a.cfg.Region,
			Bucket:       a.cfg.Bucket,
			InputPrefix:  inPrefix,
			OutputPrefix: outPrefix,
			RoleARN:      a.cfg.RoleARN,
			StateDir:     a.cfg.StateDir,
		},
		Entries: selected,
	})
	if err != nil {
		// Keep entries in queue.json so transient submission errors retry cleanly.
		return nil, err
	}

	// Publish failure Check Runs for any entries immediately rejected (e.g. budget exhausted).
	rejectedSet := make(map[string]PRBatchOutcome, len(subResp.RejectedPRs))
	for _, rej := range subResp.RejectedPRs {
		key := fmt.Sprintf("%s#%d:%s", rej.Repository, rej.PullNumber, rej.HeadSHA)
		rejectedSet[key] = rej
	}

	var acceptedEntries []BatchQueueEntry
	selectedKeys := make(map[string]bool, len(selected))
	for _, e := range selected {
		k := e.PRKey() + ":" + e.HeadSHA
		selectedKeys[k] = true
		if rej, wasRejected := rejectedSet[k]; wasRejected {
			_ = a.publishBatchOutcome(ctx, e, rej)
			continue
		}
		acceptedEntries = append(acceptedEntries, e)
	}

	job := ActiveBatchJob{
		JobARN:       subResp.JobARN,
		JobName:      subResp.JobName,
		Model:        gk.Model,
		BillingScope: gk.BillingScope,
		S3Prefix:     gk.S3Prefix,
		Entries:      acceptedEntries,
		SubmittedAt:  a.now().UTC(),
	}

	a.mu.Lock()
	remaining := a.entries[:0]
	for _, e := range a.entries {
		if selectedKeys[e.PRKey()+":"+e.HeadSHA] {
			continue
		}
		remaining = append(remaining, e)
	}
	a.entries = remaining
	if err := a.saveQueueLocked(); err != nil {
		a.mu.Unlock()
		return nil, err
	}
	if len(acceptedEntries) > 0 && strings.TrimSpace(job.JobARN) != "" {
		a.activeJobs[job.JobARN] = job
		if err := a.saveActiveJobsLocked(); err != nil {
			a.mu.Unlock()
			return nil, err
		}
	}
	a.mu.Unlock()

	if len(acceptedEntries) == 0 {
		return nil, nil
	}
	return []ActiveBatchJob{job}, nil
}

// ResumePending calls BatchReviewer.ResumePending on startup and processes any
// completed jobs back to each PR's GitHub Check Run.
func (a *BatchAggregator) ResumePending(ctx context.Context) (int, error) {
	if a.cfg.Reviewer == nil {
		return 0, nil
	}
	resumed, err := a.cfg.Reviewer.ResumePending(ctx, BatchResumeRequest{
		Batch: BatchWorkerConfig{
			Region:       a.cfg.Region,
			Bucket:       a.cfg.Bucket,
			InputPrefix:  a.cfg.InputPrefix,
			OutputPrefix: a.cfg.OutputPrefix,
			RoleARN:      a.cfg.RoleARN,
			StateDir:     a.cfg.StateDir,
		},
	})
	if err != nil {
		return 0, err
	}
	completed := 0
	for _, pollResp := range resumed {
		if !pollResp.Done {
			continue
		}
		if err := a.handleCompletedJob(ctx, pollResp); err != nil {
			return completed, err
		}
		completed++
	}
	return completed, nil
}

// PollActiveJobs polls every active Bedrock Batch job once and updates GitHub
// Check Runs for every completed or partially completed job.
func (a *BatchAggregator) PollActiveJobs(ctx context.Context) (int, error) {
	if a.cfg.Reviewer == nil {
		return 0, nil
	}
	a.mu.Lock()
	jobs := make([]ActiveBatchJob, 0, len(a.activeJobs))
	for _, j := range a.activeJobs {
		jobs = append(jobs, j)
	}
	a.mu.Unlock()

	completed := 0
	for _, job := range jobs {
		inPrefix := strings.Trim(path.Join(strings.Trim(a.cfg.InputPrefix, "/"), job.S3Prefix), "/")
		outPrefix := strings.Trim(path.Join(strings.Trim(a.cfg.OutputPrefix, "/"), job.S3Prefix), "/")
		pollResp, err := a.cfg.Reviewer.PollBatch(ctx, BatchPollRequest{
			JobARN: job.JobARN,
			Batch: BatchWorkerConfig{
				Region:       a.cfg.Region,
				Bucket:       a.cfg.Bucket,
				InputPrefix:  inPrefix,
				OutputPrefix: outPrefix,
				RoleARN:      a.cfg.RoleARN,
				StateDir:     a.cfg.StateDir,
			},
		})
		if err != nil {
			return completed, err
		}
		if !pollResp.Done {
			continue
		}
		if err := a.handleCompletedJob(ctx, pollResp); err != nil {
			return completed, err
		}
		completed++
	}
	return completed, nil
}

func (a *BatchAggregator) handleCompletedJob(ctx context.Context, pollResp BatchPollResponse) error {
	a.mu.Lock()
	job, hasJob := a.activeJobs[pollResp.JobARN]
	a.mu.Unlock()
	if !hasJob {
		return nil
	}

	outcomeByKey := make(map[string]PRBatchOutcome, len(pollResp.PRResults))
	for _, res := range pollResp.PRResults {
		key := fmt.Sprintf("%s#%d:%s", res.Repository, res.PullNumber, res.HeadSHA)
		outcomeByKey[key] = res
	}

	for _, entry := range job.Entries {
		if a.IsSuperseded(entry.Owner, entry.Repo, entry.PullNumber, entry.HeadSHA) {
			// Superseded by an interactive /review or a newer push: do not overwrite Check Run.
			continue
		}
		key := entry.PRKey() + ":" + entry.HeadSHA
		outcome, ok := outcomeByKey[key]
		if !ok {
			outcome = PRBatchOutcome{
				Repository: entry.Owner + "/" + entry.Repo,
				PullNumber: entry.PullNumber,
				HeadSHA:    entry.HeadSHA,
				OK:         false,
				Error:      fmt.Sprintf("batch job %s concluded (%s) without a review record for this PR", pollResp.JobARN, pollResp.Status),
			}
		}
		if err := a.publishBatchOutcome(ctx, entry, outcome); err != nil {
			return err
		}
	}

	a.mu.Lock()
	delete(a.activeJobs, pollResp.JobARN)
	err := a.saveActiveJobsLocked()
	a.mu.Unlock()
	return err
}

func (a *BatchAggregator) publishBatchOutcome(ctx context.Context, entry BatchQueueEntry, outcome PRBatchOutcome) error {
	if a.cfg.GitHub == nil {
		return nil
	}
	// Mint a fresh scoped installation token because Bedrock Batch jobs can
	// outlive the 1-hour GitHub installation token minted at webhook time.
	token, err := a.cfg.GitHub.CreateInstallationToken(ctx, entry.InstallationID, entry.Repo)
	if err != nil {
		return fmt.Errorf("prgateapp: mint installation token for %s: %w", entry.PRKey(), err)
	}

	checkReq := buildAgenticCheckRun(entry.HeadSHA, outcome, "batch")
	if entry.CheckRunID > 0 {
		_, err = a.cfg.GitHub.UpdateCheckRun(ctx, token, entry.Owner, entry.Repo, entry.CheckRunID, checkReq)
	} else {
		_, err = a.cfg.GitHub.CreateCheckRun(ctx, token, entry.Owner, entry.Repo, checkReq)
	}
	return err
}

func buildAgenticCheckRun(headSHA string, outcome PRBatchOutcome, mode string) CheckRunRequest {
	// CRITICAL INVARIANT: Any PR whose batch or flex review fails, degrades,
	// or expires MUST conclude as `failure` — NEVER `neutral`.
	if !outcome.OK || outcome.Result == nil || !outcome.Result.OK {
		reason := strings.TrimSpace(outcome.Error)
		if reason == "" {
			reason = "Agentic PR review failed to complete cleanly; failing closed."
		}
		return CheckRunRequest{
			Name:       CheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   fmt.Sprintf("DevCouncil PR Gate (%s): review failed (failing closed)", mode),
				Summary: reason,
			},
		}
	}

	res := outcome.Result
	hasBlocker := false
	for _, f := range res.ReviewRecord.Findings {
		if f.Severity == dc.SeverityBlocker && f.Resolution == dc.ResolutionOpen {
			hasBlocker = true
			break
		}
	}
	conclusion := "success"
	title := fmt.Sprintf("DevCouncil PR Gate (%s): signed review passed (%d finding(s))", mode, len(res.ReviewRecord.Findings))
	if hasBlocker {
		conclusion = "failure"
		title = fmt.Sprintf("DevCouncil PR Gate (%s): blocked by review findings", mode)
	}

	var b strings.Builder
	b.WriteString(res.Summary)
	fmt.Fprintf(&b, "\n\n---\n- **Inference Tier:** `%s`\n- **Review Record Key ID:** `%s`\n- **Signature:** `%s`\n- **Tokens:** %d in / %d out\n- **Settled Cost:** %d nano-USD\n",
		res.Budget.InferenceTier,
		res.ReviewRecord.KeyID,
		res.ReviewRecord.Signature,
		res.Budget.InputTokens,
		res.Budget.OutputTokens,
		res.Budget.SettledNanoUSD,
	)
	summary := b.String()
	if len(summary) > MaxCheckRunSummaryBytes {
		summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}

	var annotations []CheckRunAnnotation
	for _, c := range res.Comments {
		if len(annotations) >= MaxCheckRunAnnotations {
			break
		}
		if c.Path == "" || gitrev.CheckRepoPath(c.Path) != nil {
			continue
		}
		line := c.Line
		if line <= 0 {
			line = 1
		}
		level := "warning"
		if strings.EqualFold(c.Severity, string(dc.SeverityBlocker)) {
			level = "failure"
		}
		annotations = append(annotations, CheckRunAnnotation{
			Path:            c.Path,
			StartLine:       line,
			EndLine:         line,
			AnnotationLevel: level,
			Title:           "devcouncil/review/" + sanitizeCode(c.Persona),
			Message:         sanitizeAnnotationText(c.Body),
		})
	}

	return CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:       title,
			Summary:     summary,
			Annotations: annotations,
		},
	}
}

func atomicWriteJSON(dir, target string, payload any) error {
	raw, err := json.MarshalIndent(payload, "", "  ")
	if err != nil {
		return err
	}
	f, err := os.CreateTemp(dir, ".prgateapp-*.tmp")
	if err != nil {
		return err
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
	if err := os.Rename(tmpName, target); err != nil {
		return err
	}
	if d, err := os.Open(dir); err == nil {
		_ = d.Sync()
		_ = d.Close()
	}
	return nil
}

// ManviServeClient invokes `manvi serve` over stdio NDJSON for
// `work.review.pr` (flex) and `work.review.pr.batch.*` (batch) without ever
// passing GitHub credentials to Manvi.
type ManviServeClient struct {
	ManviBin string
	Timeout  time.Duration
}

type manviServeRequest struct {
	ID     string `json:"id"`
	Op     string `json:"op"`
	Params any    `json:"params,omitempty"`
}

type manviServeResponse struct {
	ID     string          `json:"id"`
	OK     bool            `json:"ok"`
	Result json.RawMessage `json:"result,omitempty"`
	Error  *struct {
		Code    string `json:"code"`
		Message string `json:"message"`
	} `json:"error,omitempty"`
}

func (c *ManviServeClient) call(ctx context.Context, op string, params any, out any) error {
	bin := strings.TrimSpace(c.ManviBin)
	if bin == "" {
		return errors.New("prgateapp: manvi binary is not configured")
	}
	timeout := c.Timeout
	if timeout <= 0 {
		timeout = 3 * time.Minute
	}
	runCtx, cancel := context.WithTimeout(ctx, timeout)
	defer cancel()

	reqLine, err := json.Marshal(manviServeRequest{
		ID:     "prgateapp-1",
		Op:     op,
		Params: params,
	})
	if err != nil {
		return err
	}
	reqLine = append(reqLine, '\n')

	cmd := exec.CommandContext(runCtx, bin, "serve")
	proc.ConfigureGroup(cmd)
	cmd.WaitDelay = subprocessWaitDelay
	cmd.Stdin = bytes.NewReader(reqLine)
	// Strip GitHub App webhook/relay secrets before invoking Manvi.
	var cleanEnv []string
	for _, kv := range os.Environ() {
		if strings.HasPrefix(kv, "DEVCOUNCIL_WEBHOOK_SECRET=") ||
			strings.HasPrefix(kv, "GITPULSE_PR_GATE_APP_SECRET=") ||
			strings.HasPrefix(kv, "DEVCOUNCIL_RELAY_TOKEN=") ||
			strings.HasPrefix(kv, "DEVCOUNCIL_APP_PRIVATE_KEY_FILE=") {
			continue
		}
		cleanEnv = append(cleanEnv, kv)
	}
	cmd.Env = cleanEnv

	var stdout, stderr bytes.Buffer
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	runErr, timedOut := proc.RunBounded(runCtx, cmd.Run)
	if timedOut {
		return fmt.Errorf("manvi serve %s timed out after %s", op, timeout)
	}

	scanner := bufio.NewScanner(&stdout)
	scanner.Buffer(make([]byte, 0, 64*1024), 16*1024*1024)
	for scanner.Scan() {
		line := bytes.TrimSpace(scanner.Bytes())
		if len(line) == 0 {
			continue
		}
		var resp manviServeResponse
		if err := json.Unmarshal(line, &resp); err != nil {
			continue
		}
		if resp.ID != "prgateapp-1" {
			continue
		}
		if !resp.OK {
			if resp.Error != nil {
				return fmt.Errorf("manvi %s (%s): %s", op, resp.Error.Code, resp.Error.Message)
			}
			return fmt.Errorf("manvi %s failed", op)
		}
		if out != nil {
			if err := json.Unmarshal(resp.Result, out); err != nil {
				return fmt.Errorf("decode manvi %s result: %w", op, err)
			}
		}
		return nil
	}
	if runErr != nil {
		return fmt.Errorf("manvi serve %s failed: %w", op, runErr)
	}
	return fmt.Errorf("manvi serve %s returned no response", op)
}

// ReviewPRFlex runs synchronous `work.review.pr` on Bedrock `flex` tier.
func (c *ManviServeClient) ReviewPRFlex(ctx context.Context, req FlexReviewRequest) (AgenticReviewResult, error) {
	personas := req.Personas
	for i := range personas {
		personas[i].InferenceTier = "flex"
		if personas[i].Model == "" && req.Model != "" {
			personas[i].Model = req.Model
		}
	}
	wireParams := map[string]any{
		"checkout_path": req.CheckoutPath,
		"base_sha":      req.BaseSHA,
		"head_sha":      req.HeadSHA,
		"repository":    req.Owner + "/" + req.Repo,
		"pull_number":   req.PullNumber,
		"budget_envelope": ReviewBudgetEnvelope{
			MaxSpendNanoUSD: req.MaxSpendNanoUSD,
			LedgerPath:      req.LedgerPath,
		},
	}
	if len(personas) > 0 {
		wireParams["personas"] = personas
	}
	var res AgenticReviewResult
	if err := c.call(ctx, "work.review.pr", wireParams, &res); err != nil {
		return AgenticReviewResult{}, err
	}
	return res, nil
}

// SubmitBatch invokes Manvi's `work.review.pr.batch.submit`.
func (c *ManviServeClient) SubmitBatch(ctx context.Context, req BatchSubmitRequest) (BatchSubmitResponse, error) {
	items := make([]map[string]any, 0, len(req.Entries))
	for _, e := range req.Entries {
		item := map[string]any{
			"checkout_path": e.CheckoutPath,
			"base_sha":      e.BaseSHA,
			"head_sha":      e.HeadSHA,
			"repository":    e.Owner + "/" + e.Repo,
			"pull_number":   e.PullNumber,
			"budget_envelope": ReviewBudgetEnvelope{
				MaxSpendNanoUSD: e.MaxSpendNanoUSD,
				LedgerPath:      e.LedgerPath,
			},
		}
		if len(e.Personas) > 0 {
			item["personas"] = e.Personas
		}
		items = append(items, item)
	}
	wireParams := map[string]any{
		"job_name": req.JobName,
		"model":    req.Model,
		"batch":    req.Batch,
		"items":    items,
	}
	var res BatchSubmitResponse
	if err := c.call(ctx, "work.review.pr.batch.submit", wireParams, &res); err != nil {
		return BatchSubmitResponse{}, err
	}
	return res, nil
}

// PollBatch invokes Manvi's `work.review.pr.batch.poll`.
func (c *ManviServeClient) PollBatch(ctx context.Context, req BatchPollRequest) (BatchPollResponse, error) {
	var res BatchPollResponse
	if err := c.call(ctx, "work.review.pr.batch.poll", req, &res); err != nil {
		return BatchPollResponse{}, err
	}
	return res, nil
}

// ResumePending invokes Manvi's `work.review.pr.batch.resume`.
func (c *ManviServeClient) ResumePending(ctx context.Context, req BatchResumeRequest) ([]BatchPollResponse, error) {
	var wrapper struct {
		Jobs []BatchPollResponse `json:"jobs"`
	}
	if err := c.call(ctx, "work.review.pr.batch.resume", req, &wrapper); err != nil {
		return nil, err
	}
	return wrapper.Jobs, nil
}
