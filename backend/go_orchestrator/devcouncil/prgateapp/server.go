package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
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

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret      string
	GitHub             GitHubClient
	Entitlements       EntitlementChecker
	Runner             Runner
	Sidecar            SidecarReviewer
	AutoFixPusher      AutoFixPusher
	ReviewState        *ReviewStateCache
	DefaultPersonas    []SidecarReviewPersona
	Notifier           RelayNotifier
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
}

type prGateJob struct {
	deliveryID   string
	eventType    string // "pull_request" | "merge_group"
	baseRef      string
	baseSHA      string
	headSHA      string
	pullNumber   int
	repository   RepositoryBody
	installation InstallationRef
	owner        string
	repoName     string
	// headRef, crossRepository, and isFork describe the pull request head branch
	// for auto-fix intents and Stage 2 auto-fix; merge_group jobs set isFork=true
	// (fail-closed) and leave headRef/crossRepository zero.
	headRef         string
	crossRepository bool
	isFork          bool
}

// Server serves GitHub App webhooks and runs PR Gate analyses asynchronously on
// a bounded worker pool so webhook responses always beat GitHub's 10s timeout.
type Server struct {
	cfg         ServerConfig
	deliveries  *DeliveryCache
	reviewState *ReviewStateCache
	limiter     *KeyedRateLimiter
	jobTimeout  time.Duration

	mu       sync.RWMutex
	closed   bool
	jobs     chan prGateJob
	wg       sync.WaitGroup
	inFlight sync.WaitGroup
	baseCtx  context.Context
	cancel   context.CancelFunc
}

// NewServer constructs a Server and starts its bounded worker pool.
// Call Shutdown(ctx) when stopping the server to drain in-flight jobs cleanly.
func NewServer(cfg ServerConfig) *Server {
	deliveries := cfg.Deliveries
	if deliveries == nil {
		deliveries = NewDeliveryCache(DefaultDeliveryTTL, DefaultDeliveryMaxEntries)
	}
	reviewState := cfg.ReviewState
	if reviewState == nil {
		reviewState = NewReviewStateCache(defaultReviewStateMaxEntries)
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

	baseCtx, cancel := context.WithCancel(context.Background())
	s := &Server{
		cfg:         cfg,
		deliveries:  deliveries,
		reviewState: reviewState,
		limiter:     limiter,
		jobTimeout:  jobTimeout,
		jobs:        make(chan prGateJob, queueCap),
		baseCtx:     baseCtx,
		cancel:      cancel,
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
		isFork          bool
		repository      RepositoryBody
		installation    InstallationRef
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
		isFork = ev.IsFork()
		repository = ev.Repository
		installation = ev.Installation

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
		isFork = true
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
		baseRef:         baseRef,
		baseSHA:         baseSHA,
		headSHA:         headSHA,
		pullNumber:      pullNumber,
		repository:      repository,
		installation:    installation,
		owner:           owner,
		repoName:        repoName,
		headRef:         headRef,
		crossRepository: crossRepository,
		isFork:          isFork,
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
	s.inFlight.Add(1)
	select {
	case s.jobs <- job:
		return true
	default:
		s.inFlight.Done()
		return false
	}
}

func (s *Server) workerLoop() {
	defer s.wg.Done()
	for job := range s.jobs {
		s.processJob(job)
		s.inFlight.Done()
	}
}

func (s *Server) processJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	// Stage 1 token requests only `contents: read`, `checks: write`, and `pull_requests: read`.
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.installation.ID, job.repoName)
	if err != nil {
		// Transient GitHub auth failure: clear delivery ID so redelivery retries (C4).
		s.deliveries.Remove(job.deliveryID)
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

	publishPRGateFinal := func(req CheckRunRequest) {
		pubCtx, pubCancel := context.WithTimeout(s.baseCtx, 30*time.Second)
		defer pubCancel()
		var postErr error
		if checkRunID > 0 {
			_, postErr = s.cfg.GitHub.UpdateCheckRun(pubCtx, installToken, job.owner, job.repoName, checkRunID, req)
		} else {
			_, postErr = s.cfg.GitHub.CreateCheckRun(pubCtx, installToken, job.owner, job.repoName, req)
		}
		if postErr != nil {
			// Clear delivery ID on upstream GitHub failure so redelivery can retry (C4).
			s.deliveries.Remove(job.deliveryID)
		}
	}

	publishAuxiliaryCheckRun := func(req CheckRunRequest) {
		pubCtx, pubCancel := context.WithTimeout(s.baseCtx, 30*time.Second)
		defer pubCancel()
		if _, postErr := s.cfg.GitHub.CreateCheckRun(pubCtx, installToken, job.owner, job.repoName, req); postErr != nil {
			s.deliveries.Remove(job.deliveryID)
		}
	}

	// Entitlement gate:
	//   - Public repositories ALWAYS run Stage 1 deterministic checks free and
	//     never fail closed on relay entitlement.
	//   - Private / internal repositories require server-side HMAC-authenticated
	//     entitlement from `gitpulse-relay` and fail closed on denial/error.
	var ent EntitlementResult
	if !job.repository.IsPublic() {
		var deniedCheck *CheckRunRequest
		ent, deniedCheck = s.checkPrivateEntitlement(ctx, job)
		if deniedCheck != nil {
			publishPRGateFinal(*deniedCheck)
			return
		}
	} else if s.cfg.Sidecar != nil && s.cfg.Entitlements != nil {
		// Public repos still run Stage 1 free, but check metered credits for Stage 2.
		publicEnt, entErr := s.cfg.Entitlements.CheckPrivateRepo(ctx, buildEntitlementRequest(job))
		if entErr == nil {
			ent = publicEnt
		} else {
			ent = EntitlementResult{
				AgenticReasonCode: "entitlement_check_failed",
			}
		}
	}

	// Discover bounded open sibling PRs on the same base branch before running
	// the ephemeral checkout so CLIRunner can fetch overlapping sibling SHAs
	// before purging installation credentials.
	siblings, inspectedCount, dedupDegraded := s.discoverSiblingPRs(ctx, installToken, job)

	var (
		prGateReq        CheckRunRequest
		verifyReq        CheckRunRequest
		dedupReq         CheckRunRequest
		runReport        *prgate.Report
		checkoutPath     string
		cleanupWorkspace func()
		stage1OK         bool
	)

	cloneURL := strings.TrimSpace(job.repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}

	if s.cfg.Runner == nil {
		prGateReq = buildDegradedCheckRun(job.headSHA, "DevCouncil PR Gate runner is not configured")
		verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "DevCouncil Manvi verification runner is not configured")
		dedupReq = buildDegradedDedupCheckRun(job.headSHA, "DevCouncil PR Dedup runner is not configured")
	} else {
		runReq := RunRequest{
			Owner:             job.owner,
			Repo:              job.repoName,
			CloneURL:          cloneURL,
			InstallToken:      installToken,
			BaseRef:           job.baseRef,
			BaseSHA:           job.baseSHA,
			HeadSHA:           job.headSHA,
			PullNumber:        job.pullNumber,
			EventType:         job.eventType,
			Private:           !job.repository.IsPublic(),
			Siblings:          siblings,
			InspectedSiblings: inspectedCount,
			DedupDegraded:     dedupDegraded,
		}

		if suiteWSRunner, ok := s.cfg.Runner.(SuiteWorkspaceRunner); ok && s.cfg.Sidecar != nil && job.eventType == "pull_request" {
			var suite SuiteResult
			var runErr error
			suite, checkoutPath, cleanupWorkspace, runErr = suiteWSRunner.RunSuiteWithWorkspace(ctx, runReq)
			if runErr != nil {
				if cleanupWorkspace != nil {
					cleanupWorkspace()
					cleanupWorkspace = nil
				}
				prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
				dedupReq = buildDegradedDedupCheckRun(job.headSHA, "PR Dedup evaluation failed to complete cleanly; failing closed")
			} else {
				if suite.PRGateErr != nil {
					prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				} else {
					suiteReport := suite.PRGate
					runReport = &suiteReport
					prGateReq = s.buildReportCheckRun(ctx, job.headSHA, suite.PRGate)
					stage1OK = true
				}
				verifyReq = s.buildVerifyCheckRun(ctx, job.headSHA, suite.Verify)
				dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, suite.Dedup)
			}
		} else if suiteRunner, ok := s.cfg.Runner.(SuiteRunner); ok {
			suite, runErr := suiteRunner.RunSuite(ctx, runReq)
			if runErr != nil {
				prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
				dedupReq = buildDegradedDedupCheckRun(job.headSHA, "PR Dedup evaluation failed to complete cleanly; failing closed")
			} else {
				if suite.PRGateErr != nil {
					prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				} else {
					suiteReport := suite.PRGate
					runReport = &suiteReport
					prGateReq = s.buildReportCheckRun(ctx, job.headSHA, suite.PRGate)
					stage1OK = true
				}
				verifyReq = s.buildVerifyCheckRun(ctx, job.headSHA, suite.Verify)
				dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, suite.Dedup)
			}
		} else {
			var (
				report prgate.Report
				runErr error
			)
			if wsRunner, ok := s.cfg.Runner.(WorkspaceRunner); ok && s.cfg.Sidecar != nil && job.eventType == "pull_request" {
				report, checkoutPath, cleanupWorkspace, runErr = wsRunner.RunWithWorkspace(ctx, runReq)
			} else {
				report, runErr = s.cfg.Runner.Run(ctx, runReq)
			}
			if runErr != nil {
				if cleanupWorkspace != nil {
					cleanupWorkspace()
					cleanupWorkspace = nil
				}
				prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
			} else {
				reportCopy := report
				runReport = &reportCopy
				prGateReq = s.buildReportCheckRun(ctx, job.headSHA, report)
				verifyReq = s.buildVerifyCheckRun(ctx, job.headSHA, deriveVerifyReportFromPRGate(job.baseSHA, job.headSHA, report))
				stage1OK = true
			}
			// Fallback API-level dedup report when legacy Runner is injected.
			fallbackDedup := DedupReport{
				BaseRef:           job.baseRef,
				BaseSHA:           job.baseSHA,
				HeadSHA:           job.headSHA,
				InspectedSiblings: inspectedCount,
				Degraded:          dedupDegraded,
			}
			for _, sib := range siblings {
				if len(sib.OverlappingPaths) > 0 {
					fallbackDedup.Overlaps = append(fallbackDedup.Overlaps, SiblingOverlap{
						Number:           sib.Number,
						HeadSHA:          sib.HeadSHA,
						OverlappingPaths: sib.OverlappingPaths,
					})
				}
			}
			dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, fallbackDedup)
		}
	}
	if cleanupWorkspace != nil {
		defer cleanupWorkspace()
	}

	// Run optional Stage 2 metered review for pull_request events; publishPRGateFinal
	// uses an independent bounded context so a Stage 2 timeout or error never leaves
	// Stage 1 stuck in_progress.
	if job.eventType == "pull_request" && s.cfg.Sidecar != nil && stage1OK && runReport != nil {
		stage2Note := s.runStage2AgenticReview(ctx, job, ent, *runReport, checkoutPath, cloneURL)
		if stage2Note != "" {
			scrubCtx, scrubCancel := context.WithTimeout(s.baseCtx, 15*time.Second)
			scrubbedNote, scrubErr := s.cfg.Scrubber.Scrub(scrubCtx, stage2Note)
			scrubCancel()
			if scrubErr == nil {
				prGateReq.Output.Summary = appendBoundedSummary(prGateReq.Output.Summary, scrubbedNote)
			}
		}
	}

	// Structured auto-fix intent for failing pull_request Check Runs. Merge-group
	// runs have no pull request branch to fix, so they never emit an intent.
	var intent *AutoFixIntent
	if job.eventType == "pull_request" && prGateReq.Conclusion == "failure" {
		built := BuildAutoFixIntent(job, prGateReq, runReport, time.Now())
		prGateReq.Output.Summary = AppendAutoFixIntentSummary(prGateReq.Output.Summary, built)
		intent = &built
	}

	publishPRGateFinal(prGateReq)
	publishAuxiliaryCheckRun(verifyReq)
	publishAuxiliaryCheckRun(dedupReq)

	if intent != nil && s.cfg.Notifier != nil {
		// Best-effort relay notification: never fail Check Run delivery if the
		// optional notification hook is unavailable.
		notifyCtx, notifyCancel := context.WithTimeout(ctx, 10*time.Second)
		_ = s.cfg.Notifier.NotifyAutoFixIntent(notifyCtx, *intent)
		notifyCancel()
	}
}

const maxInlineReviewComments = 50

func (s *Server) runStage2AgenticReview(ctx context.Context, job prGateJob, ent EntitlementResult, report prgate.Report, checkoutPath, cloneURL string) string {
	// Base subscriptions or exhausted metered credits skip Stage 2 cleanly with
	// zero LLM calls and zero `pull_requests: write` mutations.
	if !ent.AllowsAgenticReview() {
		code := sanitizeCode(ent.AgenticReasonCode)
		if code == "entitlement_check_failed" {
			return "Metered agentic multi-persona review unavailable: entitlement check failed (`entitlement_check_failed`); Stage 1 deterministic verification results remain authoritative."
		}
		reason := "Metered agentic multi-persona review skipped: active metered credits are required."
		if code != "" {
			reason += " (`" + code + "`)"
		}
		return reason
	}

	lastReviewedSHA := s.reviewState.LastReviewedSHA(job.repository.ID, job.owner, job.repoName, job.pullNumber)
	slices := buildSidecarDevMapSlices(report)
	var autoFixCfg *SidecarAutoFixConfig
	if ent.AllowsAutoFix() && s.cfg.AutoFixPusher != nil {
		autoFixCfg = &SidecarAutoFixConfig{
			Enabled: !job.isFork,
			IsFork:  job.isFork,
		}
	}

	reviewRes, err := s.cfg.Sidecar.ReviewPR(ctx, SidecarReviewRequest{
		CheckoutPath:    checkoutPath,
		BaseSHA:         job.baseSHA,
		HeadSHA:         job.headSHA,
		LastReviewedSHA: lastReviewedSHA,
		Repository:      job.owner + "/" + job.repoName,
		PullNumber:      job.pullNumber,
		TaskID:          fmt.Sprintf("%s-%s-pr-%d", job.owner, job.repoName, job.pullNumber),
		DevMapSlices:    slices,
		Personas:        s.cfg.DefaultPersonas,
		BudgetEnvelope: SidecarBudgetEnvelope{
			MaxSpendNanoUSD: ent.MaxRunSpendNanoUSD,
			RunID:           job.deliveryID,
		},
		AutoFix: autoFixCfg,
	})
	if err != nil {
		// Record Stage 2 failure cleanly without leaking secrets or failing Stage 1.
		return "Metered agentic multi-persona review did not complete cleanly; Stage 1 deterministic verification results remain authoritative."
	}

	// Scrub all review output through dcredact before publishing to GitHub.
	var ghComments []PullRequestReviewComment
	omittedComments := 0
	for _, c := range reviewRes.Comments {
		if c.Path == "" || gitrev.CheckRepoPath(c.Path) != nil {
			continue
		}
		if len(ghComments) >= maxInlineReviewComments {
			omittedComments++
			continue
		}
		scrubbedComment, scrubErr := s.cfg.Scrubber.Scrub(ctx, c.Body)
		if scrubErr != nil {
			return "Metered agentic review comments withheld: egress redaction failed (failing closed)."
		}
		line := c.Line
		if line <= 0 {
			line = 1
		}
		side := c.Side
		if side == "" {
			side = "RIGHT"
		}
		ghComments = append(ghComments, PullRequestReviewComment{
			Path: c.Path,
			Line: line,
			Side: side,
			Body: scrubbedComment,
		})
	}
	rawReviewBody := formatPRReviewBody(reviewRes)
	if omittedComments > 0 {
		rawReviewBody += fmt.Sprintf("\n\n_Note: %d additional inline comment(s) were omitted to stay within GitHub's %d-comment per-review limit._", omittedComments, maxInlineReviewComments)
	}
	scrubbedBody, err := s.cfg.Scrubber.Scrub(ctx, rawReviewBody)
	if err != nil {
		return "Metered agentic review output withheld: egress redaction failed (failing closed)."
	}

	// Mint least-privilege review token (`contents: read`, `checks: write`,
	// `pull_requests: write`) — never `contents: write`.
	reviewToken, err := s.cfg.GitHub.CreateScopedInstallationToken(ctx, job.installation.ID, job.repoName, InstallationPermissions{
		Contents:     "read",
		Checks:       "write",
		PullRequests: "write",
	})
	if err != nil {
		return "Metered agentic review completed, but publishing PR review comments failed."
	}
	if _, err := s.cfg.GitHub.CreatePullRequestReview(ctx, reviewToken, job.owner, job.repoName, job.pullNumber, PullRequestReviewRequest{
		CommitID: job.headSHA,
		Body:     scrubbedBody,
		Event:    "COMMENT",
		Comments: ghComments,
	}); err != nil {
		return "Metered agentic review completed, but GitHub review submission failed."
	}

	// Record the reviewed head SHA only AFTER redaction and GitHub publication
	// succeed so unpublished findings are never skipped on subsequent pushes.
	if reviewRes.ReviewedHeadSHA != "" {
		s.reviewState.RecordReviewedSHA(job.repository.ID, job.owner, job.repoName, job.pullNumber, reviewRes.ReviewedHeadSHA)
	} else {
		s.reviewState.RecordReviewedSHA(job.repository.ID, job.owner, job.repoName, job.pullNumber, job.headSHA)
	}

	note := fmt.Sprintf("Metered multi-persona review published (%d inline comment(s), signed key `%s`).", len(ghComments), sanitizeCode(reviewRes.ReviewRecord.KeyID))

	// Opt-in auto-fix commit on non-fork PRs using a separate short-lived `contents: write` token.
	if ent.AllowsAutoFix() && !job.isFork && reviewRes.AutoFix != nil && reviewRes.AutoFix.Verified && strings.TrimSpace(reviewRes.AutoFix.PatchDiff) != "" {
		headRef := strings.TrimSpace(job.headRef)
		if headRef != "" && s.cfg.AutoFixPusher != nil {
			writeToken, tokErr := s.cfg.GitHub.CreateScopedInstallationToken(ctx, job.installation.ID, job.repoName, InstallationPermissions{
				Contents: "write",
			})
			if tokErr != nil {
				note += " Verified auto-fix patch could not be pushed (scoped write token unavailable)."
			} else if commitSHA, pushErr := s.cfg.AutoFixPusher.PushAutoFix(ctx, AutoFixPushRequest{
				CloneURL:      cloneURL,
				HeadRef:       headRef,
				HeadSHA:       job.headSHA,
				WriteToken:    writeToken,
				PatchDiff:     reviewRes.AutoFix.PatchDiff,
				CommitMessage: reviewRes.AutoFix.CommitMessage,
			}); pushErr != nil || commitSHA == "" {
				note += " Verified auto-fix patch could not be pushed."
			} else {
				note += fmt.Sprintf(" Verified auto-fix commit pushed (`%s`).", sanitizeCode(commitSHA))
			}
		}
	}
	return note
}

func buildEntitlementRequest(job prGateJob) EntitlementRequest {
	return EntitlementRequest{
		HeadSHA:              job.headSHA,
		InstallationID:       job.installation.ID,
		RepositoryID:         fmt.Sprintf("%d", job.repository.ID),
		RepositoryName:       job.owner + "/" + job.repoName,
		RepositoryOwnerID:    job.repository.Owner.ID,
		RepositoryVisibility: job.repository.NormalizedVisibility(),
	}
}

func buildSidecarDevMapSlices(report prgate.Report) []SidecarDevMapSlice {
	seen := make(map[string]bool)
	var out []SidecarDevMapSlice
	add := func(p string) {
		if p == "" || p == "[withheld-secret-path]" || seen[p] || gitrev.CheckRepoPath(p) != nil {
			return
		}
		seen[p] = true
		out = append(out, SidecarDevMapSlice{
			Path:          p,
			AffectedTests: report.Blast.AffectedTests,
		})
	}
	for _, f := range report.Findings {
		add(f.Path)
	}
	for _, p := range report.SensitivePaths {
		add(p)
	}
	for _, p := range report.DependencyPaths {
		add(p)
	}
	return out
}

func formatPRReviewBody(res SidecarReviewResult) string {
	var b strings.Builder
	b.WriteString("### DevCouncil Multi-Persona Review\n\n")
	if strings.TrimSpace(res.Summary) != "" {
		b.WriteString(strings.TrimSpace(res.Summary))
		b.WriteString("\n\n")
	}
	fmt.Fprintf(&b, "- **Isolation probe**: `%s`\n", res.ReviewRecord.Isolation.Probe)
	fmt.Fprintf(&b, "- **Reviewers**: %d\n", len(res.ReviewRecord.Reviewers))
	fmt.Fprintf(&b, "- **Signed key**: `%s`\n", sanitizeCode(res.ReviewRecord.KeyID))
	if res.IncrementalFromSHA != "" {
		fmt.Fprintf(&b, "- **Incremental delta**: `%s..%s` (%d file(s) skipped)\n", res.IncrementalFromSHA[:min(8, len(res.IncrementalFromSHA))], res.ReviewedHeadSHA[:min(8, len(res.ReviewedHeadSHA))], len(res.FilesSkipped))
	}
	return b.String()
}

func appendBoundedSummary(base, addition string) string {
	combined := strings.TrimSpace(base) + "\n\n---\n" + strings.TrimSpace(addition)
	if len(combined) > MaxCheckRunSummaryBytes {
		return combined[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}
	return combined
}

func (s *Server) discoverSiblingPRs(ctx context.Context, token string, job prGateJob) ([]SiblingPR, int, []string) {
	openPRs, err := s.cfg.GitHub.ListOpenPullRequests(ctx, token, job.owner, job.repoName, job.baseRef, MaxSiblingPRs)
	if err != nil {
		return nil, 0, []string{"list_open_prs_failed"}
	}

	// Exclude self (by PR number or identical head SHA).
	var candidates []OpenPullRequest
	for _, pr := range openPRs {
		if job.pullNumber > 0 && pr.Number == job.pullNumber {
			continue
		}
		if pr.Head.SHA == "" || pr.Head.SHA == job.headSHA {
			continue
		}
		candidates = append(candidates, pr)
		if len(candidates) >= MaxSiblingPRs {
			break
		}
	}
	if len(candidates) == 0 {
		return nil, 0, nil
	}

	// Deterministic ordering by PR number ascending.
	sort.Slice(candidates, func(i, j int) bool {
		return candidates[i].Number < candidates[j].Number
	})

	// For merge_group events (pullNumber == 0), select up to MaxSiblingFetches
	// open sibling PRs on the same base branch so CLIRunner can diff target
	// files locally and run patch-id + merge-tree checks.
	if job.pullNumber <= 0 {
		limit := len(candidates)
		if limit > MaxSiblingFetches {
			limit = MaxSiblingFetches
		}
		out := make([]SiblingPR, 0, limit)
		for _, pr := range candidates[:limit] {
			out = append(out, SiblingPR{
				Number:  pr.Number,
				HeadSHA: pr.Head.SHA,
				BaseSHA: pr.Base.SHA,
			})
		}
		return out, len(candidates), nil
	}

	targetFiles, err := s.cfg.GitHub.ListPullRequestFiles(ctx, token, job.owner, job.repoName, job.pullNumber, MaxPRFilesPerPR)
	if err != nil {
		return nil, len(candidates), []string{"list_target_pr_files_failed"}
	}
	targetSet := make(map[string]struct{}, len(targetFiles))
	for _, f := range targetFiles {
		if f.Filename != "" && gitrev.CheckRepoPath(f.Filename) == nil {
			targetSet[f.Filename] = struct{}{}
		}
	}
	if len(targetSet) == 0 {
		return nil, len(candidates), nil
	}

	var (
		overlapping []SiblingPR
		degraded    []string
	)
	for _, pr := range candidates {
		sibFiles, fileErr := s.cfg.GitHub.ListPullRequestFiles(ctx, token, job.owner, job.repoName, pr.Number, MaxPRFilesPerPR)
		if fileErr != nil {
			degraded = append(degraded, fmt.Sprintf("list_sibling_files_failed_pr_%d", pr.Number))
			continue
		}
		var shared []string
		for _, f := range sibFiles {
			if _, ok := targetSet[f.Filename]; ok {
				shared = append(shared, f.Filename)
			}
		}
		if len(shared) == 0 {
			continue
		}
		sort.Strings(shared)
		overlapping = append(overlapping, SiblingPR{
			Number:           pr.Number,
			HeadSHA:          pr.Head.SHA,
			BaseSHA:          pr.Base.SHA,
			OverlappingPaths: shared,
		})
		if len(overlapping) >= MaxSiblingFetches {
			break
		}
	}
	return overlapping, len(candidates), degraded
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

	entReq := buildEntitlementRequest(job)
	res, err := s.cfg.Entitlements.CheckPrivateRepo(ctx, entReq)
	if err == nil && res.AllowsStaticChecks() {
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

func (s *Server) buildReportCheckRun(ctx context.Context, headSHA string, report prgate.Report) CheckRunRequest {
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
	}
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
