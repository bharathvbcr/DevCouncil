package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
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
	deliveryID string
	event      PullRequestEvent
	owner      string
	repoName   string
	prKey      PRKey
	seq        uint64
	ctx        context.Context
	entry      *activeJob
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
	if eventType != "pull_request" {
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
		return
	}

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

	owner, repoName, ok := splitOwnerRepo(ev.Repository.FullName)
	if !ok {
		owner = strings.TrimSpace(ev.Repository.Owner.Login)
		repoName = strings.TrimSpace(ev.Repository.Name)
	}
	if owner == "" || repoName == "" {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
		return
	}
	if ev.Installation.ID <= 0 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
		return
	}
	if !gitrev.IsSHA40(ev.PullRequest.Base.SHA) || !gitrev.IsSHA40(ev.PullRequest.Head.SHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}
	if ev.Before != "" && !gitrev.IsSHA40(ev.Before) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}
	if ev.After != "" && !gitrev.IsSHA40(ev.After) {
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
	rateKey := fmt.Sprintf("%d:%s/%s", ev.Installation.ID, owner, repoName)
	if !s.limiter.Allow(rateKey) {
		s.deliveries.Remove(deliveryID)
		w.Header().Set("Retry-After", "60")
		writeJSON(w, http.StatusTooManyRequests, map[string]string{"error": "rate_limited"})
		return
	}

	// Enqueue onto bounded worker pool and return 202 Accepted immediately (C1).
	prNum := prNumber(ev)
	if !s.enqueue(prGateJob{
		deliveryID: deliveryID,
		event:      ev,
		owner:      owner,
		repoName:   repoName,
		prKey: PRKey{
			Owner:      owner,
			Repo:       repoName,
			PullNumber: prNum,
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

func prNumber(ev PullRequestEvent) int {
	if ev.PullRequest.Number > 0 {
		return ev.PullRequest.Number
	}
	return ev.Number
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
		headSHA:   job.event.PullRequest.Head.SHA,
		beforeSHA: job.event.Before,
		cancel:    jobCancel,
	}
	job.seq = seq
	job.ctx = jobCtx
	job.entry = entry
	// A late synchronize delivery for a head an active job already replaced
	// must not cancel the newer head's job; it is discarded instead.
	stale := job.prKey.valid() && job.event.Action == "synchronize" && staleSynchronize(s.activeJobs[job.prKey], entry)
	if stale {
		entry.superseded.Store(true)
	}

	s.inFlight.Add(1)
	select {
	case s.jobs <- job:
		// A stale job is dropped before it runs; it neither cancels nor
		// joins the active jobs.
		if job.prKey.valid() && !stale {
			if job.event.Action == "synchronize" {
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

	ev := job.event
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, ev.Installation.ID, job.repoName)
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
		HeadSHA: ev.PullRequest.Head.SHA,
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

	publishFinal := func(req CheckRunRequest) (int64, error) {
		var resp *CheckRunResponse
		var postErr error
		if checkRunID > 0 {
			resp, postErr = s.cfg.GitHub.UpdateCheckRun(ctx, installToken, job.owner, job.repoName, checkRunID, req)
		} else {
			resp, postErr = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, req)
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

	// Stage 1: Unlimited deterministic static checks (public repos always run
	// free; private repos require server-side entitlement from gitpulse-relay).
	var ent EntitlementResult
	if !ev.Repository.IsPublic() {
		var deniedCheck *CheckRunRequest
		ent, deniedCheck = s.checkPrivateEntitlement(ctx, ev, job.owner, job.repoName)
		if deniedCheck != nil {
			if job.isSuperseded() {
				s.cancelSupersededCheckRun(installToken, job, checkRunID)
				return
			}
			if _, err := publishFinal(*deniedCheck); err != nil && job.isSuperseded() {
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

	report, checkReq, ok, nonDegraded := s.runStage1StaticChecks(ctx, installToken, job, lastReviewedSHA, lastMergeBaseSHA)
	if job.isSuperseded() {
		// Superseded commit: exit cleanly without publishing a degraded
		// failure Check Run or advancing PRStateStore.
		s.cancelSupersededCheckRun(installToken, job, checkRunID)
		return
	}
	var runReport *prgate.Report
	if ok {
		reportCopy := report
		runReport = &reportCopy
	}

	var intent *AutoFixIntent
	if checkReq.Conclusion == "failure" {
		built := BuildAutoFixIntent(job, checkReq, runReport, time.Now())
		checkReq.Output.Summary = AppendAutoFixIntentSummary(checkReq.Output.Summary, built)
		intent = &built
	}

	finalCheckRunID, postErr := publishFinal(checkReq)
	if postErr != nil && job.isSuperseded() {
		// Superseded while the verdict was in flight: that update failed on
		// the cancelled job context, so the run would stay in_progress.
		s.cancelSupersededCheckRun(installToken, job, checkRunID)
		return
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
	if postErr == nil && nonDegraded && checkReq.Conclusion == "success" && !job.isSuperseded() && s.stateStore != nil && job.prKey.valid() {
		mergeBase := report.MergeBaseSHA
		if !gitrev.IsSHA40(mergeBase) {
			mergeBase = ""
		}
		_ = s.stateStore.Put(ctx, job.prKey, PRState{
			LastReviewedSHA:  ev.PullRequest.Head.SHA,
			LastMergeBaseSHA: mergeBase,
			LastCheckRunID:   finalCheckRunID,
			UpdatedAt:        time.Now().UTC(),
		})
	}
	if !ok || job.isSuperseded() {
		return
	}

	// Stage 2: Metered multi-persona LLM review (and optional opt-in auto-fix).
	// Base repositories never invoke any LLM provider.
	if s.cfg.Reviewer == nil {
		return
	}
	if ev.Repository.IsPublic() && s.cfg.Entitlements != nil {
		ent, _ = s.checkEntitlementRaw(ctx, ev, job.owner, job.repoName)
	}
	if !ent.Allowed || !ent.MeteredReviewAllowed {
		return
	}
	s.runStage2MeteredReview(ctx, installToken, job, ent, report)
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
		HeadSHA:    job.event.PullRequest.Head.SHA,
		Status:     "completed",
		Conclusion: "cancelled",
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: superseded",
			Summary: "A newer push to this pull request replaced this commit before verification finished. The gate runs on the new head instead.",
		},
	})
}

// runStage1StaticChecks runs the deterministic PR Gate. ok reports that the
// runner produced a report; nonDegraded reports that the resulting Check Run is
// a real verdict, which is the condition for advancing PRStateStore.
func (s *Server) runStage1StaticChecks(ctx context.Context, installToken string, job prGateJob, lastReviewedSHA, lastMergeBaseSHA string) (report prgate.Report, checkReq CheckRunRequest, ok bool, nonDegraded bool) {
	ev := job.event
	if s.cfg.Runner == nil {
		return prgate.Report{}, buildDegradedCheckRun(ev.PullRequest.Head.SHA, "DevCouncil PR Gate runner is not configured"), false, false
	}
	prNum := prNumber(ev)
	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}
	report, runErr := s.cfg.Runner.Run(ctx, RunRequest{
		Owner:            job.owner,
		Repo:             job.repoName,
		CloneURL:         cloneURL,
		InstallToken:     installToken,
		BaseSHA:          ev.PullRequest.Base.SHA,
		HeadSHA:          ev.PullRequest.Head.SHA,
		LastReviewedSHA:  lastReviewedSHA,
		LastMergeBaseSHA: lastMergeBaseSHA,
		BeforeSHA:        ev.Before,
		PullNumber:       prNum,
		Private:          !ev.Repository.IsPublic(),
	})
	if runErr != nil {
		return prgate.Report{}, buildDegradedCheckRun(ev.PullRequest.Head.SHA, "PR Gate evaluation failed to complete cleanly; failing closed"), false, false
	}
	checkReq, nonDegraded = s.buildReportCheckRun(ctx, ev.PullRequest.Head.SHA, report)
	return report, checkReq, true, nonDegraded
}

func (s *Server) runStage2MeteredReview(ctx context.Context, installToken string, job prGateJob, ent EntitlementResult, staticReport prgate.Report) {
	ev := job.event
	prNum := ev.PullRequest.Number
	if prNum == 0 {
		prNum = ev.Number
	}
	prKey := fmt.Sprintf("%s/%s#%d", job.owner, job.repoName, prNum)

	s.lastHeadMu.Lock()
	prevHeadSHA := s.lastHeadSHAs[prKey]
	s.lastHeadMu.Unlock()

	isFork := ev.PullRequest.IsFork(ev.Repository)
	out, err := s.cfg.Reviewer.Review(ctx, Stage2ReviewRequest{
		Owner:           job.owner,
		Repo:            job.repoName,
		PullNumber:      prNum,
		BaseSHA:         ev.PullRequest.Base.SHA,
		HeadSHA:         ev.PullRequest.Head.SHA,
		HeadRef:         ev.PullRequest.Head.Ref,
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
	s.lastHeadSHAs[prKey] = ev.PullRequest.Head.SHA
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
		_, _ = s.cfg.GitHub.CreatePullRequestReview(ctx, installToken, job.owner, job.repoName, prNum, PullRequestReviewRequest{
			CommitID: ev.PullRequest.Head.SHA,
			Body:     "DevCouncil multi-persona review",
			Event:    "COMMENT",
			Comments: comments,
		})
	}

	// Opt-in verified auto-fix commit: strictly non-fork, verified by dcverify +
	// devmap, pushed with a separate short-lived `contents: write` token, and
	// NEVER merges the pull request.
	if ent.AutoFixAllowed && !isFork && s.cfg.AutoFixPusher != nil &&
		out.AutoFix != nil && out.AutoFix.Verified && out.AutoFix.RigorPassed && out.AutoFix.DevMapPassed {
		writeToken, tokenErr := s.cfg.GitHub.CreateWriteInstallationToken(ctx, ev.Installation.ID, job.repoName)
		if tokenErr == nil && writeToken != "" {
			_ = s.cfg.AutoFixPusher.PushAutoFix(ctx, writeToken, job.owner, job.repoName, ev.PullRequest.Head.Ref, out.AutoFix.Patch)
		}
	}
}

func (s *Server) checkEntitlementRaw(ctx context.Context, ev PullRequestEvent, owner, repoName string) (EntitlementResult, error) {
	if s.cfg.Entitlements == nil {
		return EntitlementResult{}, nil
	}
	entReq := EntitlementRequest{
		HeadSHA:              ev.PullRequest.Head.SHA,
		InstallationID:       ev.Installation.ID,
		RepositoryID:         fmt.Sprintf("%d", ev.Repository.ID),
		RepositoryName:       owner + "/" + repoName,
		RepositoryOwnerID:    ev.Repository.Owner.ID,
		RepositoryVisibility: ev.Repository.NormalizedVisibility(),
	}
	return s.cfg.Entitlements.CheckPrivateRepo(ctx, entReq)
}

func (s *Server) checkPrivateEntitlement(ctx context.Context, ev PullRequestEvent, owner, repoName string) (EntitlementResult, *CheckRunRequest) {
	headSHA := ev.PullRequest.Head.SHA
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

	res, err := s.checkEntitlementRaw(ctx, ev, owner, repoName)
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
	isDegraded := len(report.Degraded) > 0 ||
		report.Summary.Degraded > 0 ||
		len(report.Blast.Degraded) > 0 ||
		report.Blast.Error ||
		report.Outcome == prgate.OutcomeError

	// CRITICAL INVARIANT: Degraded NEVER maps to `neutral` or `success`.
	conclusion := "failure"
	if report.Outcome == prgate.OutcomeSuccess && !isDegraded && report.Summary.BlockingFindings == 0 {
		conclusion = "success"
	}

	title := buildCheckTitle(report, conclusion, isDegraded)

	rendered, err := prgate.RenderScrubbed(ctx, report, s.cfg.Scrubber)
	var summary string
	if err != nil {
		// Fail closed if egress scrubbing itself fails: never leak unscrubbed output
		// and never report success when egress scrubbing failed.
		isDegraded = true
		conclusion = "failure"
		title = "DevCouncil PR Gate: egress scrubbing failed (failing closed)"
		summary = "Egress redaction failed while rendering the PR Gate summary; failing closed."
	} else {
		summary = rendered.Markdown
		if len(summary) > MaxCheckRunSummaryBytes {
			summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
		}
	}

	annotations := buildCheckAnnotations(report)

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

func buildCheckTitle(report prgate.Report, conclusion string, isDegraded bool) string {
	if isDegraded {
		return fmt.Sprintf("DevCouncil PR Gate: degraded (%d incomplete check(s); failing closed)", max(len(report.Degraded), report.Summary.Degraded))
	}
	if conclusion == "success" {
		return fmt.Sprintf("DevCouncil PR Gate: passed (%d file(s) verified)", report.Summary.ChangedFiles)
	}
	return fmt.Sprintf("DevCouncil PR Gate: blocked (%d blocking finding(s))", report.Summary.BlockingFindings)
}

func buildCheckAnnotations(report prgate.Report) []CheckRunAnnotation {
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
		if d.Path == "" {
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
