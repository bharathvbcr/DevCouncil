package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prreview"
)

const (
	// DefaultWorkerCount bounds concurrent PR clone + analysis jobs.
	DefaultWorkerCount = 4
	// DefaultQueueCapacity bounds pending accepted webhooks before returning 503.
	DefaultQueueCapacity = 64
	// DefaultJobTimeout bounds each background PR Gate execution.
	DefaultJobTimeout = 5 * time.Minute
	// DefaultRateLimitPerMinute bounds accepted webhooks per installation/repo.
	DefaultRateLimitPerMinute = 30
)

// Stage2ReviewRequest carries the context handed to a Stage 2 metered
// multi-persona PR reviewer.
type Stage2ReviewRequest struct {
	Owner           string
	Repo            string
	PullNumber      int
	BaseSHA         string
	HeadSHA         string
	HeadRef         string
	PreviousHeadSHA string
	IsFork          bool
	BudgetNanoUSD   int64
	AutoFixAllowed  bool
	StaticReport    prgate.Report
}

// Stage2ReviewOutput is returned by a Stage 2 metered multi-persona reviewer.
type Stage2ReviewOutput struct {
	Review  *prreview.ReviewResult
	AutoFix *prreview.AutoFixResult
}

// Stage2Reviewer executes Stage 2 metered multi-persona reviews (and optional
// verified opt-in auto-fix generation) natively in Go.
type Stage2Reviewer interface {
	Review(ctx context.Context, req Stage2ReviewRequest) (*Stage2ReviewOutput, error)
}

// AutoFixPusher pushes a verified opt-in auto-fix patch to a non-fork PR branch
// using a separate short-lived `contents: write` installation token.
type AutoFixPusher interface {
	PushAutoFix(ctx context.Context, writeToken, owner, repo, headRef string, patch prreview.AutoFixPatch) error
}

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret      string
	GitHub             GitHubClient
	Entitlements       EntitlementChecker
	Runner             Runner
	Reviewer           Stage2Reviewer
	AutoFixPusher      AutoFixPusher
	Notifier           RelayNotifier
	StateStore         PRStateStore
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
}

type activeJob struct {
	seq        uint64
	headSHA    string
	beforeSHA  string
	cancel     context.CancelFunc
	superseded atomic.Bool
}

type prGateJob struct {
	deliveryID   string
	eventType    string // "pull_request" | "merge_group"
	action       string // pull_request action; empty for merge_group
	baseRef      string
	baseSHA      string
	headSHA      string
	beforeSHA    string // pull_request synchronize "before"; empty otherwise
	pullNumber   int
	repository   RepositoryBody
	installation InstallationRef
	owner        string
	repoName     string
	// headRef carries the pull request head branch for auto-fix intents, or
	// MergeGroup.HeadRef as a fallback PR-number hint for merge_group jobs.
	headRef         string
	crossRepository bool
	// prKey, seq, ctx and entry track supersession of in-flight jobs for the
	// same pull request; prKey is invalid (PullNumber 0) for merge_group jobs.
	prKey PRKey
	seq   uint64
	ctx   context.Context
	entry *activeJob
}

func (j prGateJob) isSuperseded() bool {
	return j.entry != nil && j.entry.superseded.Load()
}

// Server serves GitHub App webhooks and runs PR Gate analyses asynchronously on
// a bounded worker pool so webhook responses always beat GitHub's 10s timeout.
type Server struct {
	cfg        ServerConfig
	deliveries *DeliveryCache
	limiter    *KeyedRateLimiter
	stateStore PRStateStore
	jobTimeout time.Duration

	mu           sync.RWMutex
	closed       bool
	jobs         chan prGateJob
	wg           sync.WaitGroup
	inFlight     sync.WaitGroup
	baseCtx      context.Context
	cancel       context.CancelFunc
	lastHeadMu   sync.Mutex
	lastHeadSHAs map[string]string
	activeMu     sync.Mutex
	nextSeq      uint64
	activeJobs   map[PRKey][]*activeJob
}

// NewServer constructs a Server and starts its bounded worker pool.
// Call Shutdown(ctx) when stopping the server to drain in-flight jobs cleanly.
func NewServer(cfg ServerConfig) *Server {
	deliveries := cfg.Deliveries
	if deliveries == nil {
		deliveries = NewDeliveryCache(DefaultDeliveryTTL, DefaultDeliveryMaxEntries)
	}
	limiter := cfg.RateLimiter
	if limiter == nil {
		rpm := cfg.RateLimitPerMinute
		if rpm <= 0 {
			rpm = DefaultRateLimitPerMinute
		}
		limiter = NewKeyedRateLimiter(rpm, rpm)
	}
	workers := cfg.WorkerCount
	if workers <= 0 {
		workers = DefaultWorkerCount
	}
	queueCap := cfg.QueueCapacity
	if queueCap <= 0 {
		queueCap = DefaultQueueCapacity
	}
	jobTimeout := cfg.JobTimeout
	if jobTimeout <= 0 {
		jobTimeout = DefaultJobTimeout
	}

	stateStore := cfg.StateStore
	if stateStore == nil {
		stateStore = NewMemoryPRStateStore()
	}

	if cfg.GitHub != nil {
		if _, already := cfg.GitHub.(*ScrubbingGitHubClient); !already {
			cfg.GitHub = &ScrubbingGitHubClient{
				Inner:    cfg.GitHub,
				Scrubber: cfg.Scrubber,
			}
		}
	}

	baseCtx, cancel := context.WithCancel(context.Background())
	s := &Server{
		cfg:          cfg,
		deliveries:   deliveries,
		limiter:      limiter,
		jobTimeout:   jobTimeout,
		jobs:         make(chan prGateJob, queueCap),
		baseCtx:      baseCtx,
		cancel:       cancel,
		lastHeadSHAs: make(map[string]string),
		stateStore:   stateStore,
		activeJobs:   make(map[PRKey][]*activeJob),
	}
	for i := 0; i < workers; i++ {
		s.wg.Add(1)
		go s.workerLoop()
	}
	return s
}

// WaitIdle blocks until all currently queued and running PR Gate jobs finish,
// or until ctx expires. Useful for deterministic tests and graceful draining.
func (s *Server) WaitIdle(ctx context.Context) error {
	done := make(chan struct{})
	go func() {
		s.inFlight.Wait()
		close(done)
	}()
	select {
	case <-done:
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

// Shutdown stops accepting new webhook jobs and waits for active workers to
// drain cleanly until ctx expires.
func (s *Server) Shutdown(ctx context.Context) error {
	s.mu.Lock()
	if !s.closed {
		s.closed = true
		close(s.jobs)
	}
	s.mu.Unlock()

	done := make(chan struct{})
	go func() {
		s.wg.Wait()
		close(done)
	}()
	select {
	case <-done:
		s.cancel()
		return nil
	case <-ctx.Done():
		s.cancel()
		return ctx.Err()
	}
}

// Handler returns the HTTP handler exposing `GET /healthz` and
// `POST /webhooks/github`.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", s.handleHealthz)
	mux.HandleFunc("/webhooks/github", s.handleGitHubWebhook)
	return mux
}

func (s *Server) handleHealthz(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":                 true,
		"webhook_configured": s.cfg.WebhookSecret != "",
	})
}

func (s *Server) handleGitHubWebhook(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	// Fail closed when webhook secret is unset.
	if s.cfg.WebhookSecret == "" {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "webhook_secret_unconfigured"})
		return
	}

	body, err := io.ReadAll(io.LimitReader(r.Body, MaxWebhookBodyBytes+1))
	if err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "read_body_failed"})
		return
	}
	if len(body) > MaxWebhookBodyBytes {
		writeJSON(w, http.StatusRequestEntityTooLarge, map[string]string{"error": "payload_too_large"})
		return
	}

	sigHeader := r.Header.Get("X-Hub-Signature-256")
	if !VerifyWebhookSignature(s.cfg.WebhookSecret, body, sigHeader) {
		writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_signature"})
		return
	}

	deliveryID := strings.TrimSpace(r.Header.Get("X-GitHub-Delivery"))
	if deliveryID == "" || len(deliveryID) > 128 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_delivery_id"})
		return
	}

	eventType := strings.TrimSpace(r.Header.Get("X-GitHub-Event"))
	if eventType == "ping" {
		writeJSON(w, http.StatusOK, map[string]string{"status": "pong"})
		return
	}

	var (
		baseRef         string
		baseSHA         string
		headSHA         string
		pullNumber      int
		headRef         string
		crossRepository bool
		repository      RepositoryBody
		installation    InstallationRef
		action          string
		beforeSHA       string
		afterSHA        string
	)

	switch eventType {
	case "pull_request":
		var ev PullRequestEvent
		if err := json.Unmarshal(body, &ev); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
			return
		}
		switch ev.Action {
		case "opened", "synchronize", "reopened":
		default:
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
			return
		}
		baseRef = normalizeBranchRef(ev.PullRequest.Base.Ref)
		baseSHA = ev.PullRequest.Base.SHA
		headSHA = ev.PullRequest.Head.SHA
		pullNumber = ev.PullRequest.Number
		if pullNumber == 0 {
			pullNumber = ev.Number
		}
		headRef = strings.TrimSpace(ev.PullRequest.Head.Ref)
		crossRepository = ev.IsCrossRepository()
		repository = ev.Repository
		installation = ev.Installation
		action = ev.Action
		beforeSHA = ev.Before
		afterSHA = ev.After

	case "merge_group":
		var ev MergeGroupEvent
		if err := json.Unmarshal(body, &ev); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
			return
		}
		if ev.Action != "checks_requested" {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
			return
		}
		baseRef = normalizeBranchRef(ev.MergeGroup.BaseRef)
		baseSHA = ev.MergeGroup.BaseSHA
		headSHA = ev.MergeGroup.HeadSHA
		headRef = strings.TrimSpace(ev.MergeGroup.HeadRef)
		repository = ev.Repository
		installation = ev.Installation

	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
		return
	}

	owner, repoName, ok := splitOwnerRepo(repository.FullName)
	if !ok {
		owner = strings.TrimSpace(repository.Owner.Login)
		repoName = strings.TrimSpace(repository.Name)
	}
	if owner == "" || repoName == "" {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
		return
	}
	if installation.ID <= 0 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
		return
	}
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}
	if beforeSHA != "" && !gitrev.IsSHA40(beforeSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}
	if afterSHA != "" && !gitrev.IsSHA40(afterSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}
	if s.cfg.GitHub == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "github_client_unconfigured"})
		return
	}

	// Replay check BEFORE consuming rate-limit budget or enqueueing.
	if s.deliveries.SeenOrRecord(deliveryID) {
		w.Header().Set("X-DevCouncil-Duplicate", "true")
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "duplicate_ignored",
			"duplicate":   true,
			"delivery_id": deliveryID,
		})
		return
	}

	// Per-installation + repository rate limiting (C5). On rejection, clear
	// deliveryID so a later redelivery is not permanently dropped (C4).
	rateKey := fmt.Sprintf("%d:%s/%s", installation.ID, owner, repoName)
	if !s.limiter.Allow(rateKey) {
		s.deliveries.Remove(deliveryID)
		w.Header().Set("Retry-After", "60")
		writeJSON(w, http.StatusTooManyRequests, map[string]string{"error": "rate_limited"})
		return
	}

	// Enqueue onto bounded worker pool and return 202 Accepted immediately (C1).
	if !s.enqueue(prGateJob{
		deliveryID:      deliveryID,
		eventType:       eventType,
		action:          action,
		baseRef:         baseRef,
		baseSHA:         baseSHA,
		headSHA:         headSHA,
		beforeSHA:       beforeSHA,
		pullNumber:      pullNumber,
		repository:      repository,
		installation:    installation,
		owner:           owner,
		repoName:        repoName,
		headRef:         headRef,
		crossRepository: crossRepository,
		prKey: PRKey{
			Owner:      owner,
			Repo:       repoName,
			PullNumber: pullNumber,
		},
	}) {
		s.deliveries.Remove(deliveryID)
		w.Header().Set("Retry-After", "30")
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "worker_queue_full"})
		return
	}

	writeJSON(w, http.StatusAccepted, map[string]any{
		"status":      "accepted",
		"delivery_id": deliveryID,
	})
}

func (s *Server) enqueue(job prGateJob) bool {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if s.closed {
		return false
	}

	s.activeMu.Lock()
	s.nextSeq++
	seq := s.nextSeq
	jobCtx, jobCancel := context.WithCancel(s.baseCtx)
	entry := &activeJob{
		seq:       seq,
		headSHA:   job.headSHA,
		beforeSHA: job.beforeSHA,
		cancel:    jobCancel,
	}
	job.seq = seq
	job.ctx = jobCtx
	job.entry = entry
	// A late synchronize delivery for a head an active job already replaced
	// must not cancel the newer head's job; it is discarded instead.
	stale := job.prKey.valid() && job.action == "synchronize" && staleSynchronize(s.activeJobs[job.prKey], entry)
	if stale {
		entry.superseded.Store(true)
	}

	s.inFlight.Add(1)
	select {
	case s.jobs <- job:
		// A stale job is dropped before it runs; it neither cancels nor
		// joins the active jobs.
		if job.prKey.valid() && !stale {
			if job.action == "synchronize" {
				for _, prev := range s.activeJobs[job.prKey] {
					prev.superseded.Store(true)
					prev.cancel()
				}
				s.activeJobs[job.prKey] = []*activeJob{entry}
			} else {
				s.activeJobs[job.prKey] = append(s.activeJobs[job.prKey], entry)
			}
		}
		s.activeMu.Unlock()
		return true
	default:
		s.inFlight.Done()
		s.activeMu.Unlock()
		jobCancel()
		return false
	}
}

// staleSynchronize reports whether next is a delayed synchronize delivery for
// a head that an active job's push already replaced. A push whose before SHA
// is an active job's head (including a reset back to an earlier head) is a
// genuine successor and is never stale.
func staleSynchronize(active []*activeJob, next *activeJob) bool {
	for _, prev := range active {
		if next.beforeSHA != "" && next.beforeSHA == prev.headSHA {
			return false
		}
	}
	for _, prev := range active {
		if prev.beforeSHA != "" && prev.beforeSHA == next.headSHA {
			return true
		}
	}
	return false
}

func (s *Server) workerLoop() {
	defer s.wg.Done()
	for job := range s.jobs {
		s.processJob(job)
		s.inFlight.Done()
	}
}

func (s *Server) processJob(job prGateJob) {
	defer func() {
		if job.entry != nil {
			job.entry.cancel()
			if job.prKey.valid() {
				s.activeMu.Lock()
				entries := s.activeJobs[job.prKey]
				kept := entries[:0]
				for _, e := range entries {
					if e != job.entry {
						kept = append(kept, e)
					}
				}
				if len(kept) == 0 {
					delete(s.activeJobs, job.prKey)
				} else {
					s.activeJobs[job.prKey] = kept
				}
				s.activeMu.Unlock()
			}
		}
	}()

	// Discard stale jobs superseded while waiting in s.jobs before doing any work.
	if job.isSuperseded() {
		return
	}

	parentCtx := job.ctx
	if parentCtx == nil {
		parentCtx = s.baseCtx
	}
	ctx, cancel := context.WithTimeout(parentCtx, s.jobTimeout)
	defer cancel()

	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.installation.ID, job.repoName)
	if err != nil {
		if job.isSuperseded() {
			return
		}
		// Transient GitHub auth failure: clear delivery ID so redelivery retries (C4).
		s.deliveries.Remove(job.deliveryID)
		return
	}
	if job.isSuperseded() {
		return
	}

	// Post initial `in_progress` Check Run so GitHub displays live progress while
	// analysis runs asynchronously (C1).
	var checkRunID int64
	if initialResp, initErr := s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, CheckRunRequest{
		Name:    CheckRunName,
		HeadSHA: job.headSHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: running verification",
			Summary: "Static verification (secret scan, anti-stub rigor, DevMap blast qualification) is in progress.",
		},
	}); initErr == nil && initialResp != nil {
		checkRunID = initialResp.ID
	}
	if job.isSuperseded() {
		s.cancelSupersededCheckRun(installToken, job, checkRunID)
		return
	}

	// finalEgressFailedClosed records whether the publish boundary replaced the
	// final PR Gate verdict with its fail-closed Check Run because scrubbing
	// failed there. Such a run is degraded: it never advances the baseline.
	finalEgressFailedClosed := false
	publishPRGateFinal := func(req CheckRunRequest) (int64, error) {
		var resp *CheckRunResponse
		var postErr error
		publishCtx, egress := withEgressScrubOutcome(ctx)
		if checkRunID > 0 {
			resp, postErr = s.cfg.GitHub.UpdateCheckRun(publishCtx, installToken, job.owner, job.repoName, checkRunID, req)
		} else {
			resp, postErr = s.cfg.GitHub.CreateCheckRun(publishCtx, installToken, job.owner, job.repoName, req)
		}
		if egress.failedClosed() {
			finalEgressFailedClosed = true
		}
		if postErr != nil {
			// Clear delivery ID on upstream GitHub failure so redelivery can retry (C4).
			s.deliveries.Remove(job.deliveryID)
			return checkRunID, postErr
		}
		finalID := checkRunID
		if resp != nil && resp.ID > 0 {
			finalID = resp.ID
		}
		return finalID, nil
	}

	publishAuxiliaryCheckRun := func(req CheckRunRequest) {
		if _, postErr := s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, req); postErr != nil {
			s.deliveries.Remove(job.deliveryID)
		}
	}

	// Stage 1: Unlimited deterministic static checks. Entitlement gate:
	//   - Public repositories ALWAYS run free and never consult the relay.
	//   - Private / internal repositories require server-side HMAC-authenticated
	//     entitlement from `gitpulse-relay` and fail closed on denial/error.
	var ent EntitlementResult
	if !job.repository.IsPublic() {
		var deniedCheck *CheckRunRequest
		ent, deniedCheck = s.checkPrivateEntitlement(ctx, job)
		if deniedCheck != nil {
			if job.isSuperseded() {
				s.cancelSupersededCheckRun(installToken, job, checkRunID)
				return
			}
			if _, err := publishPRGateFinal(*deniedCheck); err != nil && job.isSuperseded() {
				s.cancelSupersededCheckRun(installToken, job, checkRunID)
			}
			return
		}
	}
	if job.isSuperseded() {
		s.cancelSupersededCheckRun(installToken, job, checkRunID)
		return
	}

	var lastReviewedSHA, lastMergeBaseSHA string
	if s.stateStore != nil && job.prKey.valid() {
		if st, ok, stateErr := s.stateStore.Get(ctx, job.prKey); stateErr == nil && ok && gitrev.IsSHA40(st.LastReviewedSHA) {
			lastReviewedSHA = st.LastReviewedSHA
			if gitrev.IsSHA40(st.LastMergeBaseSHA) {
				lastMergeBaseSHA = st.LastMergeBaseSHA
			}
		}
	}

	// Discover bounded open sibling PRs on the same base branch before running
	// the ephemeral checkout so CLIRunner can fetch overlapping sibling SHAs
	// before purging installation credentials.
	siblings, inspectedCount, dedupDegraded := s.discoverSiblingPRs(ctx, installToken, job)

	stage1 := s.runStage1StaticChecks(ctx, installToken, job, stage1Inputs{
		lastReviewedSHA:   lastReviewedSHA,
		lastMergeBaseSHA:  lastMergeBaseSHA,
		siblings:          siblings,
		inspectedSiblings: inspectedCount,
		dedupDegraded:     dedupDegraded,
	})
	if job.isSuperseded() {
		// Superseded commit: exit cleanly without publishing a degraded
		// failure Check Run or advancing PRStateStore.
		s.cancelSupersededCheckRun(installToken, job, checkRunID)
		return
	}
	report := stage1.report
	prGateReq := stage1.prGate
	var runReport *prgate.Report
	if stage1.ok {
		reportCopy := report
		runReport = &reportCopy
	}

	// Structured auto-fix intent for failing pull_request Check Runs. Merge-group
	// runs have no pull request branch to fix, so they never emit an intent.
	var intent *AutoFixIntent
	if job.eventType == "pull_request" && prGateReq.Conclusion == "failure" {
		built := BuildAutoFixIntent(job, prGateReq, runReport, time.Now())
		prGateReq.Output.Summary = AppendAutoFixIntentSummary(prGateReq.Output.Summary, built)
		intent = &built
	}

	finalCheckRunID, postErr := publishPRGateFinal(prGateReq)
	if postErr != nil && job.isSuperseded() {
		// Superseded while the verdict was in flight: that update failed on
		// the cancelled job context, so the run would stay in_progress.
		s.cancelSupersededCheckRun(installToken, job, checkRunID)
		return
	}
	if !job.isSuperseded() {
		publishAuxiliaryCheckRun(stage1.verify)
		publishAuxiliaryCheckRun(stage1.dedup)
	}

	if intent != nil && s.cfg.Notifier != nil {
		// Best-effort relay notification: never fail Check Run delivery if the
		// optional notification hook is unavailable.
		notifyCtx, notifyCancel := context.WithTimeout(ctx, 10*time.Second)
		_ = s.cfg.Notifier.NotifyAutoFixIntent(notifyCtx, *intent)
		notifyCancel()
	}
	// Advance the incremental baseline only on an accepted (success) verdict.
	// A blocking but non-degraded failure must stay inside the next run's
	// range, or its unresolved findings would drop out of enforcement.
	if postErr == nil && stage1.nonDegraded && !finalEgressFailedClosed && prGateReq.Conclusion == "success" && !job.isSuperseded() && s.stateStore != nil && job.prKey.valid() {
		mergeBase := report.MergeBaseSHA
		if !gitrev.IsSHA40(mergeBase) {
			mergeBase = ""
		}
		_ = s.stateStore.Put(ctx, job.prKey, PRState{
			LastReviewedSHA:  job.headSHA,
			LastMergeBaseSHA: mergeBase,
			LastCheckRunID:   finalCheckRunID,
			UpdatedAt:        time.Now().UTC(),
		})
	}
	if !stage1.ok || job.isSuperseded() {
		return
	}

	// Stage 2: Metered multi-persona LLM review (and optional opt-in auto-fix).
	// Base repositories never invoke any LLM provider, and merge_group runs
	// have no pull request to review.
	if s.cfg.Reviewer == nil || job.eventType != "pull_request" || job.pullNumber <= 0 {
		return
	}
	if job.repository.IsPublic() && s.cfg.Entitlements != nil {
		ent, _ = s.checkEntitlementRaw(ctx, job)
	}
	if !ent.Allowed || !ent.MeteredReviewAllowed {
		return
	}
	s.runStage2MeteredReview(ctx, job, ent, report)
}

// cancelSupersededCheckRun completes the in_progress Check Run of a job that a
// newer push superseded, so the replaced commit does not show a run that stays
// "running" forever. The job context is already cancelled, so the update uses a
// short-lived context derived from the server base context. It publishes no
// verdict and never touches PRStateStore.
func (s *Server) cancelSupersededCheckRun(installToken string, job prGateJob, checkRunID int64) {
	if checkRunID <= 0 {
		return
	}
	ctx, cancel := context.WithTimeout(s.baseCtx, 10*time.Second)
	defer cancel()
	_, _ = s.cfg.GitHub.UpdateCheckRun(ctx, installToken, job.owner, job.repoName, checkRunID, CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    job.headSHA,
		Status:     "completed",
		Conclusion: "cancelled",
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: superseded",
			Summary: "A newer push to this pull request replaced this commit before verification finished. The gate runs on the new head instead.",
		},
	})
}

// stage1Inputs carries the incremental-review baseline and the discovered
// sibling PRs into runStage1StaticChecks.
type stage1Inputs struct {
	lastReviewedSHA   string
	lastMergeBaseSHA  string
	siblings          []SiblingPR
	inspectedSiblings int
	dedupDegraded     []string
}

// stage1Result is the outcome of the deterministic Stage 1 suite. ok reports
// that the runner produced a pr-gate report; nonDegraded reports that the
// pr-gate Check Run is a real verdict, which is the condition for advancing
// PRStateStore. verify and dedup are the auxiliary Check Runs.
type stage1Result struct {
	report      prgate.Report
	ok          bool
	nonDegraded bool
	prGate      CheckRunRequest
	verify      CheckRunRequest
	dedup       CheckRunRequest
}

// runStage1StaticChecks runs the deterministic PR Gate suite (pr-gate,
// verify, and pr-dedup).
func (s *Server) runStage1StaticChecks(ctx context.Context, installToken string, job prGateJob, in stage1Inputs) stage1Result {
	var res stage1Result
	if s.cfg.Runner == nil {
		res.prGate = buildDegradedCheckRun(job.headSHA, "DevCouncil PR Gate runner is not configured")
		res.verify = buildDegradedVerifyCheckRun(job.headSHA, "DevCouncil Manvi verification runner is not configured")
		res.dedup = buildDegradedDedupCheckRun(job.headSHA, "DevCouncil PR Dedup runner is not configured")
		return res
	}
	cloneURL := strings.TrimSpace(job.repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}
	runReq := RunRequest{
		Owner:             job.owner,
		Repo:              job.repoName,
		CloneURL:          cloneURL,
		InstallToken:      installToken,
		BaseRef:           job.baseRef,
		BaseSHA:           job.baseSHA,
		HeadSHA:           job.headSHA,
		LastReviewedSHA:   in.lastReviewedSHA,
		LastMergeBaseSHA:  in.lastMergeBaseSHA,
		BeforeSHA:         job.beforeSHA,
		PullNumber:        job.pullNumber,
		EventType:         job.eventType,
		Private:           !job.repository.IsPublic(),
		Siblings:          in.siblings,
		InspectedSiblings: in.inspectedSiblings,
		DedupDegraded:     in.dedupDegraded,
	}

	if suiteRunner, isSuite := s.cfg.Runner.(SuiteRunner); isSuite {
		suite, runErr := suiteRunner.RunSuite(ctx, runReq)
		if runErr != nil {
			res.prGate = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
			res.verify = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
			res.dedup = buildDegradedDedupCheckRun(job.headSHA, "PR Dedup evaluation failed to complete cleanly; failing closed")
			return res
		}
		if suite.PRGateErr != nil {
			res.prGate = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		} else {
			res.report = suite.PRGate
			res.ok = true
			res.prGate, res.nonDegraded = s.buildReportCheckRun(ctx, job.headSHA, suite.PRGate)
		}
		res.verify = s.buildVerifyCheckRun(ctx, job.headSHA, suite.Verify)
		res.dedup = s.buildDedupCheckRun(ctx, job.headSHA, suite.Dedup)
		return res
	}

	report, runErr := s.cfg.Runner.Run(ctx, runReq)
	if runErr != nil {
		res.prGate = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		res.verify = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
	} else {
		res.report = report
		res.ok = true
		res.prGate, res.nonDegraded = s.buildReportCheckRun(ctx, job.headSHA, report)
		res.verify = s.buildVerifyCheckRun(ctx, job.headSHA, deriveVerifyReportFromPRGate(job.baseSHA, job.headSHA, report))
	}
	// Fallback API-level dedup report when legacy Runner is injected.
	fallbackDedup := DedupReport{
		BaseRef:           job.baseRef,
		BaseSHA:           job.baseSHA,
		HeadSHA:           job.headSHA,
		InspectedSiblings: in.inspectedSiblings,
		Degraded:          in.dedupDegraded,
	}
	for _, sib := range in.siblings {
		if len(sib.OverlappingPaths) > 0 {
			fallbackDedup.Overlaps = append(fallbackDedup.Overlaps, SiblingOverlap{
				Number:           sib.Number,
				HeadSHA:          sib.HeadSHA,
				OverlappingPaths: sib.OverlappingPaths,
			})
		}
	}
	res.dedup = s.buildDedupCheckRun(ctx, job.headSHA, fallbackDedup)
	return res
}

func (s *Server) runStage2MeteredReview(ctx context.Context, job prGateJob, ent EntitlementResult, staticReport prgate.Report) {
	prNum := job.pullNumber
	prKey := fmt.Sprintf("%s/%s#%d", job.owner, job.repoName, prNum)

	s.lastHeadMu.Lock()
	prevHeadSHA := s.lastHeadSHAs[prKey]
	s.lastHeadMu.Unlock()

	isFork := job.crossRepository
	out, err := s.cfg.Reviewer.Review(ctx, Stage2ReviewRequest{
		Owner:           job.owner,
		Repo:            job.repoName,
		PullNumber:      prNum,
		BaseSHA:         job.baseSHA,
		HeadSHA:         job.headSHA,
		HeadRef:         job.headRef,
		PreviousHeadSHA: prevHeadSHA,
		IsFork:          isFork,
		BudgetNanoUSD:   ent.ReviewBudgetNanoUSD,
		AutoFixAllowed:  ent.AutoFixAllowed && !isFork,
		StaticReport:    staticReport,
	})
	if err != nil || out == nil {
		return
	}

	s.lastHeadMu.Lock()
	s.lastHeadSHAs[prKey] = job.headSHA
	s.lastHeadMu.Unlock()

	// Publish scrubbed inline PR review comments (Event is forced to "COMMENT";
	// autonomous approval or merging is strictly prohibited).
	if out.Review != nil && len(out.Review.InlineComments) > 0 {
		comments := make([]PullRequestReviewComment, 0, len(out.Review.InlineComments))
		for _, c := range out.Review.InlineComments {
			body := c.Body
			if s.cfg.Scrubber != nil {
				scrubbed, scrubErr := s.cfg.Scrubber.Scrub(ctx, body)
				if scrubErr != nil {
					// Fail closed: never post unscrubbed LLM output.
					return
				}
				body = scrubbed
			}
			side := c.Side
			if side == "" {
				side = "RIGHT"
			}
			comments = append(comments, PullRequestReviewComment{
				Path: c.Path,
				Line: c.Line,
				Side: side,
				Body: body,
			})
		}
		// The job token is pull_requests:read; posting the review uses a
		// separate short-lived pull_requests:write token. If it cannot be
		// minted, no review is posted.
		reviewToken, tokenErr := s.cfg.GitHub.CreateReviewInstallationToken(ctx, job.installation.ID, job.repoName)
		if tokenErr == nil && reviewToken != "" {
			_, _ = s.cfg.GitHub.CreatePullRequestReview(ctx, reviewToken, job.owner, job.repoName, prNum, PullRequestReviewRequest{
				CommitID: job.headSHA,
				Body:     "DevCouncil multi-persona review",
				Event:    "COMMENT",
				Comments: comments,
			})
		}
	}

	// Opt-in verified auto-fix commit: strictly non-fork, verified by dcverify +
	// devmap, pushed with a separate short-lived `contents: write` token, and
	// NEVER merges the pull request.
	if ent.AutoFixAllowed && !isFork && s.cfg.AutoFixPusher != nil &&
		out.AutoFix != nil && out.AutoFix.Verified && out.AutoFix.RigorPassed && out.AutoFix.DevMapPassed {
		// The commit message is the only free text this push publishes: scrub
		// it at this boundary too, and push nothing if scrubbing fails.
		patch := out.AutoFix.Patch
		scrubbedMsg, scrubErr := s.cfg.Scrubber.Scrub(ctx, patch.CommitMessage)
		if scrubErr != nil {
			return
		}
		patch.CommitMessage = scrubbedMsg
		writeToken, tokenErr := s.cfg.GitHub.CreateWriteInstallationToken(ctx, job.installation.ID, job.repoName)
		if tokenErr == nil && writeToken != "" {
			_ = s.cfg.AutoFixPusher.PushAutoFix(ctx, writeToken, job.owner, job.repoName, job.headRef, patch)
		}
	}
}

func (s *Server) entitlementRequest(job prGateJob) EntitlementRequest {
	return EntitlementRequest{
		HeadSHA:              job.headSHA,
		InstallationID:       job.installation.ID,
		RepositoryID:         fmt.Sprintf("%d", job.repository.ID),
		RepositoryName:       job.owner + "/" + job.repoName,
		RepositoryOwnerID:    job.repository.Owner.ID,
		RepositoryVisibility: job.repository.NormalizedVisibility(),
	}
}

func (s *Server) checkEntitlementRaw(ctx context.Context, job prGateJob) (EntitlementResult, error) {
	if s.cfg.Entitlements == nil {
		return EntitlementResult{}, nil
	}
	return s.cfg.Entitlements.CheckPrivateRepo(ctx, s.entitlementRequest(job))
}

func (s *Server) discoverSiblingPRs(ctx context.Context, token string, job prGateJob) ([]SiblingPR, int, []string) {
	snapshot, err := s.cfg.GitHub.QuerySiblingPRs(ctx, token, job.owner, job.repoName, job.baseRef, MaxSiblingPRs, MaxPRFilesPerPR)
	if err != nil {
		return nil, 0, []string{"list_open_prs_failed"}
	}

	var degraded []string
	if snapshot.OpenPRsHasNextPage {
		degraded = append(degraded, "open_prs_truncated")
	}
	if snapshot.MergeQueueHasNextPage {
		degraded = append(degraded, "merge_queue_entries_truncated")
	}

	// Exclude self ONLY by PR number (for pull_request) or active merge-queue
	// membership (for merge_group, with MergeGroup.HeadRef parsing fallback
	// when mergeQueue is null or unsupported). Never skip distinct PRs that
	// happen to share job.headSHA.
	excludedPRs := make(map[int]struct{})
	if job.pullNumber > 0 {
		excludedPRs[job.pullNumber] = struct{}{}
	}
	if job.eventType == "merge_group" || job.pullNumber <= 0 {
		if snapshot.MergeQueueAvailable && len(snapshot.MergeQueuePRNumbers) > 0 {
			for _, num := range snapshot.MergeQueuePRNumbers {
				if num > 0 {
					excludedPRs[num] = struct{}{}
				}
			}
		} else if num, ok := parseMergeGroupHeadRefPRNumber(job.headRef); ok {
			excludedPRs[num] = struct{}{}
		}
	}

	var (
		targetPR   *GraphQLPullRequest
		candidates []GraphQLPullRequest
	)
	for i := range snapshot.OpenPRs {
		pr := snapshot.OpenPRs[i]
		if job.pullNumber > 0 && pr.Number == job.pullNumber {
			prCopy := pr
			targetPR = &prCopy
			if pr.FilesHasNextPage {
				degraded = append(degraded, "target_pr_files_truncated")
			}
			continue
		}
		if _, excluded := excludedPRs[pr.Number]; excluded {
			continue
		}
		if pr.HeadSHA == "" {
			continue
		}
		if len(candidates) >= MaxSiblingPRs {
			degraded = append(degraded, "open_prs_truncated")
			break
		}
		candidates = append(candidates, pr)
	}
	if len(candidates) == 0 {
		return nil, 0, dedupAndSortStrings(degraded)
	}

	// Deterministic ordering by PR number ascending.
	sort.Slice(candidates, func(i, j int) bool {
		return candidates[i].Number < candidates[j].Number
	})

	// For merge_group events (pullNumber == 0), select up to MaxSiblingFetches
	// non-queued open sibling PRs on the same base branch so CLIRunner can diff
	// target files locally and run patch-id + merge-tree checks.
	if job.pullNumber <= 0 {
		for _, pr := range candidates {
			if pr.FilesHasNextPage {
				degraded = append(degraded, fmt.Sprintf("sibling_files_truncated_pr_%d", pr.Number))
			}
		}
		limit := len(candidates)
		if limit > MaxSiblingFetches {
			limit = MaxSiblingFetches
			degraded = append(degraded, "sibling_fetches_truncated")
		}
		out := make([]SiblingPR, 0, limit)
		for _, pr := range candidates[:limit] {
			out = append(out, SiblingPR{
				Number:  pr.Number,
				HeadSHA: pr.HeadSHA,
				BaseSHA: pr.BaseSHA,
			})
		}
		return out, len(candidates), dedupAndSortStrings(degraded)
	}

	targetSet := make(map[string]struct{})
	if targetPR != nil {
		for _, path := range targetPR.Files {
			if path != "" && gitrev.CheckRepoPath(path) == nil {
				targetSet[path] = struct{}{}
			}
		}
	} else {
		targetFiles, fileErr := s.cfg.GitHub.ListPullRequestFiles(ctx, token, job.owner, job.repoName, job.pullNumber, MaxPRFilesPerPR)
		if fileErr != nil {
			degraded = append(degraded, "list_target_pr_files_failed")
			return nil, len(candidates), dedupAndSortStrings(degraded)
		}
		for _, f := range targetFiles {
			if f.Filename != "" && gitrev.CheckRepoPath(f.Filename) == nil {
				targetSet[f.Filename] = struct{}{}
			}
		}
	}
	if len(targetSet) == 0 {
		return nil, len(candidates), dedupAndSortStrings(degraded)
	}

	var overlapping []SiblingPR
	for _, pr := range candidates {
		if pr.FilesHasNextPage {
			degraded = append(degraded, fmt.Sprintf("sibling_files_truncated_pr_%d", pr.Number))
		}
		var shared []string
		seenPath := make(map[string]struct{})
		for _, path := range pr.Files {
			if _, ok := targetSet[path]; ok {
				if _, dup := seenPath[path]; !dup {
					seenPath[path] = struct{}{}
					shared = append(shared, path)
				}
			}
		}
		if len(shared) == 0 {
			continue
		}
		if len(overlapping) >= MaxSiblingFetches {
			degraded = append(degraded, "sibling_fetches_truncated")
			break
		}
		sort.Strings(shared)
		overlapping = append(overlapping, SiblingPR{
			Number:           pr.Number,
			HeadSHA:          pr.HeadSHA,
			BaseSHA:          pr.BaseSHA,
			OverlappingPaths: shared,
		})
	}
	return overlapping, len(candidates), dedupAndSortStrings(degraded)
}

// parseMergeGroupHeadRefPRNumber extracts the pull request number from a GitHub
// Merge Queue branch ref such as `refs/heads/gh-readonly-queue/main/pr-42-abc123`
// or `refs/heads/gh-readonly-queue/main/pr-42`. Used only as a fallback when
// GraphQL `repository.mergeQueue` is unavailable or returns null.
func parseMergeGroupHeadRefPRNumber(headRef string) (int, bool) {
	trimmed := strings.TrimSpace(headRef)
	if trimmed == "" {
		return 0, false
	}
	idx := strings.LastIndex(trimmed, "/pr-")
	var rest string
	if idx >= 0 {
		rest = trimmed[idx+len("/pr-"):]
	} else if strings.HasPrefix(trimmed, "pr-") {
		rest = trimmed[len("pr-"):]
	} else {
		return 0, false
	}
	end := 0
	for end < len(rest) && rest[end] >= '0' && rest[end] <= '9' {
		end++
	}
	if end == 0 {
		return 0, false
	}
	num, err := strconv.Atoi(rest[:end])
	if err != nil || num <= 0 {
		return 0, false
	}
	return num, true
}

func dedupAndSortStrings(items []string) []string {
	if len(items) == 0 {
		return nil
	}
	seen := make(map[string]struct{}, len(items))
	out := make([]string, 0, len(items))
	for _, s := range items {
		if s == "" {
			continue
		}
		if _, ok := seen[s]; !ok {
			seen[s] = struct{}{}
			out = append(out, s)
		}
	}
	if len(out) == 0 {
		return nil
	}
	sort.Strings(out)
	return out
}

func (s *Server) checkPrivateEntitlement(ctx context.Context, job prGateJob) (EntitlementResult, *CheckRunRequest) {
	headSHA := job.headSHA
	if s.cfg.Entitlements == nil {
		req := CheckRunRequest{
			Name:       CheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Gate: private repository entitlement unconfigured",
				Summary: "Private repository verification requires server-side entitlement verification via GitPulse Relay. Entitlement checking is not configured on this app instance; failing closed.",
			},
		}
		return EntitlementResult{}, &req
	}

	res, err := s.checkEntitlementRaw(ctx, job)
	if err == nil && res.Allowed {
		return res, nil
	}

	conclusion := "failure"
	title := "DevCouncil PR Gate: entitlement verification failed"
	summary := "Private repository entitlement verification could not be completed; failing closed."

	if err == nil && (res.QuotaLimited || res.TierRequired || res.ReasonCode == "pr_gate_quota_exceeded" || res.ReasonCode == "quota_exceeded" || res.ReasonCode == "feature_required" || res.ReasonCode == "account_not_found" || res.ReasonCode == "tier_required" || res.ReasonCode == "entitlement_denied") {
		conclusion = "action_required"
		if res.QuotaLimited || strings.Contains(res.ReasonCode, "quota") {
			title = "DevCouncil PR Gate: private repository quota exceeded"
			summary = "This private repository has exceeded its hosted DevCouncil PR Gate quota. Upgrade your GitPulse / DevCouncil subscription plan to resume private PR verification. Public repositories always run free."
		} else {
			title = "DevCouncil PR Gate: paid subscription required for private repositories"
			summary = "Hosted DevCouncil PR Gate requires an active Pro, Team, or Enterprise subscription for private and internal repositories. Public repositories always run 100% free."
		}
	}

	if code := sanitizeCode(res.ReasonCode); code != "" {
		summary += "\n\nReason code: `" + code + "`"
	}

	req := CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:   title,
			Summary: summary,
		},
	}
	return res, &req
}

func (s *Server) buildReportCheckRun(ctx context.Context, headSHA string, report prgate.Report) (CheckRunRequest, bool) {
	rendered, err := prgate.RenderScrubbed(ctx, report, s.cfg.Scrubber)
	if err != nil {
		// Fail closed if egress scrubbing itself fails: never leak unscrubbed output,
		// never publish annotations, and never report success when egress scrubbing failed.
		// A scrubbing failure is degraded, so the run never counts as non-degraded.
		return CheckRunRequest{
			Name:       CheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:       "DevCouncil PR Gate: egress scrubbing failed (failing closed)",
				Summary:     "Egress redaction failed while rendering the PR Gate summary; failing closed.",
				Annotations: nil,
			},
		}, false
	}

	scrubbed := rendered.Report
	r := scrubbed.Report()

	isDegraded := len(r.Degraded) > 0 ||
		r.Summary.Degraded > 0 ||
		len(r.Blast.Degraded) > 0 ||
		r.Blast.Error ||
		r.Outcome == prgate.OutcomeError

	// CRITICAL INVARIANT: Degraded NEVER maps to `neutral` or `success`.
	conclusion := "failure"
	if r.Outcome == prgate.OutcomeSuccess && !isDegraded && r.Summary.BlockingFindings == 0 {
		conclusion = "success"
	}

	title := buildCheckTitle(scrubbed, conclusion, isDegraded)
	summary := enforceMaxSummaryBytes(rendered.Markdown)

	annotations := buildCheckAnnotations(scrubbed)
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
	}, !isDegraded
}

func buildDegradedCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: verification degraded (failing closed)",
			Summary: summary,
		},
	}
}

func buildCheckTitle(scrubbed prgate.ScrubbedReport, conclusion string, isDegraded bool) string {
	report := scrubbed.Report()
	if isDegraded {
		return fmt.Sprintf("DevCouncil PR Gate: degraded (%d incomplete check(s); failing closed)", max(len(report.Degraded), report.Summary.Degraded))
	}
	if conclusion == "success" {
		return fmt.Sprintf("DevCouncil PR Gate: passed (%d file(s) verified)", report.Summary.ChangedFiles)
	}
	return fmt.Sprintf("DevCouncil PR Gate: blocked (%d blocking finding(s))", report.Summary.BlockingFindings)
}

func buildCheckAnnotations(scrubbed prgate.ScrubbedReport) []CheckRunAnnotation {
	report := scrubbed.Report()
	var out []CheckRunAnnotation
	for _, f := range report.Findings {
		if len(out) >= MaxCheckRunAnnotations {
			break
		}
		if f.Path == "" || f.Path == "[withheld-secret-path]" {
			continue
		}
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			continue
		}
		line := f.Line
		if line <= 0 {
			line = 1
		}
		level := "warning"
		if f.Blocking || f.HardSafety {
			level = "failure"
		}
		msg := sanitizeAnnotationText(f.Message)
		if msg == "" {
			msg = "DevCouncil PR Gate finding (" + sanitizeCode(f.GapType) + ")"
		}
		out = append(out, CheckRunAnnotation{
			Path:            f.Path,
			StartLine:       line,
			EndLine:         line,
			AnnotationLevel: level,
			Title:           "devcouncil/" + sanitizeCode(f.GapType),
			Message:         msg,
		})
	}
	for _, d := range report.Degraded {
		if len(out) >= MaxCheckRunAnnotations {
			break
		}
		if d.Path == "" || d.Path == "[withheld-secret-path]" {
			continue
		}
		if err := gitrev.CheckRepoPath(d.Path); err != nil {
			continue
		}
		out = append(out, CheckRunAnnotation{
			Path:            d.Path,
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "failure",
			Title:           "devcouncil/degraded/" + sanitizeCode(d.Code),
			Message:         sanitizeAnnotationText(d.Message),
		})
	}
	return out
}

func sanitizeAnnotationText(raw string) string {
	var b strings.Builder
	for _, r := range raw {
		if b.Len() >= 240 {
			break
		}
		if r < 0x20 || r == 0x7f {
			b.WriteByte(' ')
		} else {
			b.WriteRune(r)
		}
	}
	return strings.TrimSpace(b.String())
}

func splitOwnerRepo(fullName string) (string, string, bool) {
	owner, repo, ok := strings.Cut(strings.TrimSpace(fullName), "/")
	if !ok || owner == "" || repo == "" || strings.Contains(repo, "/") {
		return "", "", false
	}
	return owner, repo, true
}

func writeJSON(w http.ResponseWriter, status int, payload any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(payload)
}
