package prgateapp

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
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
	// DefaultAutoFixUSDCeilingNano is the default per-run spend cap ($2.00).
	DefaultAutoFixUSDCeilingNano uint64 = 2_000_000_000
	// budgetHMACDomainPrefix matches Manvi's BudgetEnvelopeClaims HMAC domain.
	budgetHMACDomainPrefix = "waylode-budget-envelope-v1:"
	budgetEnvelopePrefix   = "gpbe_"
)

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret      string
	GitHub             GitHubClient
	Entitlements       EntitlementChecker
	Runner             Runner
	AutoFixRunner      AutoFixRunner
	AutoFixPolicy      *AutoFixPolicy
	BudgetSigningKey   *[32]byte
	Notifier           RelayNotifier
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
}

type prGateJobKind int

const (
	jobKindPRGate prGateJobKind = iota
	jobKindAutoFix
)

type prGateJob struct {
	kind         prGateJobKind
	deliveryID   string
	eventType    string // "pull_request" | "merge_group" | "check_run"
	event        PullRequestEvent
	baseRef      string
	baseSHA      string
	headSHA      string
	pullNumber   int
	repository   RepositoryBody
	installation InstallationRef
	owner        string
	repoName     string
	// headRef and crossRepository describe the pull request head branch for
	// auto-fix intents; both are zero for merge_group jobs.
	headRef         string
	crossRepository bool
}

// Server serves GitHub App webhooks and runs PR Gate analyses asynchronously on
// a bounded worker pool so webhook responses always beat GitHub's 10s timeout.
type Server struct {
	cfg        ServerConfig
	deliveries *DeliveryCache
	limiter    *KeyedRateLimiter
	jobTimeout time.Duration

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
		cfg:        cfg,
		deliveries: deliveries,
		limiter:    limiter,
		jobTimeout: jobTimeout,
		jobs:       make(chan prGateJob, queueCap),
		baseCtx:    baseCtx,
		cancel:     cancel,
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
		jobKind         prGateJobKind
		prEvent         PullRequestEvent
		baseRef         string
		baseSHA         string
		headSHA         string
		pullNumber      int
		headRef         string
		crossRepository bool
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
		jobKind = jobKindPRGate
		prEvent = ev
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
		jobKind = jobKindPRGate
		baseRef = normalizeBranchRef(ev.MergeGroup.BaseRef)
		baseSHA = ev.MergeGroup.BaseSHA
		headSHA = ev.MergeGroup.HeadSHA
		repository = ev.Repository
		installation = ev.Installation

	case "check_run":
		var crEv CheckRunEvent
		if err := json.Unmarshal(body, &crEv); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
			return
		}
		if crEv.Action != "requested_action" || crEv.RequestedAction.Identifier != CheckRunActionAutoFix {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
			return
		}
		if len(crEv.CheckRun.PullRequests) == 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_pull_request"})
			return
		}
		prRef := crEv.CheckRun.PullRequests[0]
		if prRef.Head.SHA == "" {
			prRef.Head.SHA = crEv.CheckRun.HeadSHA
		}
		// Reject cross-repository forks before consuming credits or enqueueing.
		if prRef.IsCrossRepoFork(crEv.Repository) {
			writeJSON(w, http.StatusForbidden, map[string]string{"error": "cross_repo_fork_rejected"})
			return
		}
		if _, err := ValidateHeadBranchRef(prRef.Head.Ref); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_head_ref"})
			return
		}
		prEvent = PullRequestEvent{
			Action: "requested_action",
			Number: prRef.Number,
			PullRequest: PullRequestBody{
				Number: prRef.Number,
				State:  "open",
				Base:   prRef.Base,
				Head:   prRef.Head,
			},
			Repository:   crEv.Repository,
			Installation: crEv.Installation,
		}
		jobKind = jobKindAutoFix
		baseRef = normalizeBranchRef(prRef.Base.Ref)
		baseSHA = prRef.Base.SHA
		headSHA = prRef.Head.SHA
		pullNumber = prRef.Number
		headRef = strings.TrimSpace(prRef.Head.Ref)
		crossRepository = false
		repository = crEv.Repository
		installation = crEv.Installation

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
		kind:            jobKind,
		deliveryID:      deliveryID,
		eventType:       eventType,
		event:           prEvent,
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
	if job.kind == jobKindAutoFix {
		s.processAutoFixJob(job)
		return
	}

	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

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
		var postErr error
		if checkRunID > 0 {
			_, postErr = s.cfg.GitHub.UpdateCheckRun(ctx, installToken, job.owner, job.repoName, checkRunID, req)
		} else {
			_, postErr = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, req)
		}
		if postErr != nil {
			// Clear delivery ID on upstream GitHub failure so redelivery can retry (C4).
			s.deliveries.Remove(job.deliveryID)
		}
	}

	publishAuxiliaryCheckRun := func(req CheckRunRequest) {
		if _, postErr := s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, req); postErr != nil {
			s.deliveries.Remove(job.deliveryID)
		}
	}

	// Entitlement gate:
	//   - Public repositories ALWAYS run free and never consult the relay.
	//   - Private / internal repositories require server-side HMAC-authenticated
	//     entitlement from `gitpulse-relay` and fail closed on denial/error.
	if !job.repository.IsPublic() {
		if deniedCheck := s.checkPrivateEntitlement(ctx, job); deniedCheck != nil {
			publishPRGateFinal(*deniedCheck)
			return
		}
	}

	// Discover bounded open sibling PRs on the same base branch before running
	// the ephemeral checkout so CLIRunner can fetch overlapping sibling SHAs
	// before purging installation credentials.
	siblings, inspectedCount, dedupDegraded := s.discoverSiblingPRs(ctx, installToken, job)

	var (
		prGateReq CheckRunRequest
		verifyReq CheckRunRequest
		dedupReq  CheckRunRequest
	)

	var runReport *prgate.Report
	if s.cfg.Runner == nil {
		prGateReq = buildDegradedCheckRun(job.headSHA, "DevCouncil PR Gate runner is not configured")
		verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "DevCouncil Manvi verification runner is not configured")
		dedupReq = buildDegradedDedupCheckRun(job.headSHA, "DevCouncil PR Dedup runner is not configured")
	} else {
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
			PullNumber:        job.pullNumber,
			EventType:         job.eventType,
			Private:           !job.repository.IsPublic(),
			Siblings:          siblings,
			InspectedSiblings: inspectedCount,
			DedupDegraded:     dedupDegraded,
		}

		if suiteRunner, ok := s.cfg.Runner.(SuiteRunner); ok {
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
				}
				verifyReq = s.buildVerifyCheckRun(ctx, job.headSHA, suite.Verify)
				dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, suite.Dedup)
			}
		} else {
			report, runErr := s.cfg.Runner.Run(ctx, runReq)
			if runErr != nil {
				prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
			} else {
				reportCopy := report
				runReport = &reportCopy
				prGateReq = s.buildReportCheckRun(ctx, job.headSHA, report)
				verifyReq = s.buildVerifyCheckRun(ctx, job.headSHA, deriveVerifyReportFromPRGate(job.baseSHA, job.headSHA, report))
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

	blockingFailure := prGateReq.Conclusion == "failure" && runReport != nil && runReport.Summary.BlockingFindings > 0
	// Advertise the metered auto-fix requested_action on failing same-repo PRs
	// when AutoFixRunner is configured.
	sameRepoEligible := job.eventType == "pull_request" && s.cfg.AutoFixRunner != nil && !job.event.IsCrossRepoFork()
	if blockingFailure && sameRepoEligible {
		if _, err := ValidateHeadBranchRef(job.event.PullRequest.Head.Ref); err == nil {
			prGateReq.Actions = append(prGateReq.Actions, CheckRunAction{
				Label:       "Run Metered Auto-Fix",
				Description: "Reserve credits and push a verified Manvi fix commit to this PR branch",
				Identifier:  CheckRunActionAutoFix,
			})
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

	// Optional repo auto-fix policy: automatically trigger metered remediation
	// on blocking findings for eligible same-repository PRs.
	if blockingFailure && sameRepoEligible && s.cfg.AutoFixPolicy != nil && s.cfg.AutoFixPolicy.AutoTriggerOnBlocking {
		if _, err := ValidateHeadBranchRef(job.event.PullRequest.Head.Ref); err == nil {
			s.processAutoFixJob(prGateJob{
				kind:         jobKindAutoFix,
				deliveryID:   job.deliveryID + ":autofix",
				eventType:    "check_run",
				event:        job.event,
				baseRef:      job.baseRef,
				baseSHA:      job.baseSHA,
				headSHA:      job.headSHA,
				pullNumber:   job.pullNumber,
				repository:   job.repository,
				installation: job.installation,
				owner:        job.owner,
				repoName:     job.repoName,
				headRef:      job.headRef,
			})
		}
	}
}

func (s *Server) processAutoFixJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	ev := job.event
	headSHA := ev.PullRequest.Head.SHA

	// Use a read-only token for status updates until credit reservation succeeds.
	readToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, ev.Installation.ID, job.repoName)
	if err != nil {
		s.deliveries.Remove(job.deliveryID)
		return
	}

	publishAutoFix := func(token string, checkRunID int64, req CheckRunRequest) int64 {
		req.Name = AutoFixCheckRunName
		req.HeadSHA = headSHA
		var resp *CheckRunResponse
		var postErr error
		if checkRunID > 0 {
			resp, postErr = s.cfg.GitHub.UpdateCheckRun(ctx, token, job.owner, job.repoName, checkRunID, req)
		} else {
			resp, postErr = s.cfg.GitHub.CreateCheckRun(ctx, token, job.owner, job.repoName, req)
		}
		if postErr != nil {
			s.deliveries.Remove(job.deliveryID)
			return checkRunID
		}
		if resp != nil && resp.ID > 0 {
			return resp.ID
		}
		return checkRunID
	}

	// Guard 1: Fail closed on cross-repository forks BEFORE reserving credits
	// or minting any `contents: write` token.
	if ev.IsCrossRepoFork() {
		publishAutoFix(readToken, 0, CheckRunRequest{
			Status:     "completed",
			Conclusion: "action_required",
			Output: CheckRunOutput{
				Title:   "DevCouncil Auto-Fix: cross-repository fork rejected",
				Summary: "Metered auto-fix is disabled for cross-repository fork pull requests; failing closed without reserving credits or minting a write token.",
			},
		})
		return
	}

	headRef, refErr := ValidateHeadBranchRef(ev.PullRequest.Head.Ref)
	if refErr != nil {
		publishAutoFix(readToken, 0, CheckRunRequest{
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Auto-Fix: invalid PR head branch",
				Summary: "Auto-fix requires a valid same-repository head branch ref; failing closed.",
			},
		})
		return
	}

	if s.cfg.AutoFixRunner == nil || s.cfg.Entitlements == nil {
		publishAutoFix(readToken, 0, CheckRunRequest{
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Auto-Fix: service unconfigured",
				Summary: "Metered auto-fix runner or credit entitlement service is not configured; failing closed.",
			},
		})
		return
	}

	checkRunID := publishAutoFix(readToken, 0, CheckRunRequest{
		Status: "in_progress",
		Output: CheckRunOutput{
			Title:   "DevCouncil Auto-Fix: reserving credits",
			Summary: fmt.Sprintf("Reserving metered compute credits for branch `%s`.", headRef),
		},
	})

	prNum := ev.PullRequest.Number
	if prNum == 0 {
		prNum = ev.Number
	}
	requestedCeiling := DefaultAutoFixUSDCeilingNano
	if s.cfg.AutoFixPolicy != nil && s.cfg.AutoFixPolicy.DefaultUSDCeilingNano > 0 {
		requestedCeiling = s.cfg.AutoFixPolicy.DefaultUSDCeilingNano
	}

	// Phase 1: Reserve credits with `gitpulse-relay` BEFORE minting write token.
	reserveRes, reserveErr := s.cfg.Entitlements.ReserveAutoFixCredits(ctx, AutoFixReserveRequest{
		IdempotencyKey:          "reserve:" + job.deliveryID,
		InstallationID:          ev.Installation.ID,
		RepositoryID:            fmt.Sprintf("%d", ev.Repository.ID),
		RepositoryName:          job.owner + "/" + job.repoName,
		RepositoryOwnerID:       ev.Repository.Owner.ID,
		RepositoryVisibility:    ev.Repository.NormalizedVisibility(),
		PullNumber:              prNum,
		HeadRef:                 headRef,
		HeadSHA:                 headSHA,
		RequestedUSDCeilingNano: requestedCeiling,
	})
	if reserveErr != nil || !reserveRes.Allowed || strings.TrimSpace(reserveRes.ReservationID) == "" || reserveRes.AuthorizedUSDCeilingNano == 0 {
		conclusion := "failure"
		title := "DevCouncil Auto-Fix: credit reservation failed"
		summary := "Could not reserve metered auto-fix credits from GitPulse Relay; failing closed without minting a write token."
		if reserveErr == nil && (reserveRes.InsufficientCredits || reserveRes.TierRequired) {
			conclusion = "action_required"
			title = "DevCouncil Auto-Fix: credits or paid plan required"
			summary = "Metered auto-fix requires available credits and an active paid plan. No write token was minted."
		}
		if code := sanitizeCode(reserveRes.ReasonCode); code != "" {
			summary += "\n\nReason code: `" + code + "`"
		}
		publishAutoFix(readToken, checkRunID, CheckRunRequest{
			Status:     "completed",
			Conclusion: conclusion,
			Output: CheckRunOutput{
				Title:   title,
				Summary: summary,
			},
		})
		return
	}

	// Phase 2 settlement is guaranteed via defer with a detached context so
	// unused credits are always released on error, cancellation, or timeout.
	settleStatus := "failed"
	var actualSpendNano uint64
	var fixCommitSHA string
	var settleReason string
	defer func() {
		settleCtx, settleCancel := context.WithTimeout(context.Background(), 15*time.Second)
		defer settleCancel()
		_, _ = s.cfg.Entitlements.SettleAutoFixCredits(settleCtx, AutoFixSettleRequest{
			IdempotencyKey:  "settle:" + job.deliveryID,
			ReservationID:   reserveRes.ReservationID,
			InstallationID:  ev.Installation.ID,
			RepositoryID:    fmt.Sprintf("%d", ev.Repository.ID),
			ActualSpendNano: actualSpendNano,
			Status:          settleStatus,
			FixCommitSHA:    fixCommitSHA,
			Reason:          settleReason,
		})
	}()

	// Mint single-repository `contents: write` + `checks: write` token ONLY
	// after credit reservation succeeded.
	writeToken, err := s.cfg.GitHub.CreateAutoFixToken(ctx, ev.Installation.ID, job.repoName)
	if err != nil {
		settleReason = "write_token_failed"
		publishAutoFix(readToken, checkRunID, CheckRunRequest{
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Auto-Fix: failed to mint repository write token",
				Summary: "Failed to mint single-repository write token after credit reservation; unused credits have been released.",
			},
		})
		return
	}

	var envelope string
	if s.cfg.BudgetSigningKey != nil {
		signed, signErr := signAutoFixBudgetEnvelope(
			fmt.Sprintf("pr-autofix-%s-%s-%d", job.owner, job.repoName, prNum),
			reserveRes.AuthorizedUSDCeilingNano,
			time.Now().Add(s.jobTimeout),
			*s.cfg.BudgetSigningKey,
		)
		if signErr != nil {
			settleReason = "budget_envelope_sign_failed"
			publishAutoFix(readToken, checkRunID, CheckRunRequest{
				Status:     "completed",
				Conclusion: "failure",
				Output: CheckRunOutput{
					Title:   "DevCouncil Auto-Fix: budget envelope signing failed",
					Summary: "Failed to sign Manvi budget envelope; failing closed and releasing reserved credits.",
				},
			})
			return
		}
		envelope = signed
	}

	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}

	res, runErr := s.cfg.AutoFixRunner.RunAutoFix(ctx, AutoFixRequest{
		Owner:                    job.owner,
		Repo:                     job.repoName,
		CloneURL:                 cloneURL,
		WriteToken:               writeToken,
		BaseSHA:                  ev.PullRequest.Base.SHA,
		HeadSHA:                  headSHA,
		HeadRef:                  headRef,
		PullNumber:               prNum,
		Private:                  !ev.Repository.IsPublic(),
		ReservationID:            reserveRes.ReservationID,
		AuthorizedUSDCeilingNano: reserveRes.AuthorizedUSDCeilingNano,
		BudgetEnvelope:           envelope,
	})
	actualSpendNano = res.ActualSpendNano
	fixCommitSHA = res.FixCommitSHA

	if res.BudgetExhausted {
		settleStatus = "budget_exhausted"
		settleReason = "usd_ceiling_reached"
		publishAutoFix(readToken, checkRunID, CheckRunRequest{
			Status:     "completed",
			Conclusion: "action_required",
			Output: CheckRunOutput{
				Title:   "DevCouncil Auto-Fix: spend ceiling reached",
				Summary: fmt.Sprintf("Manvi halted execution after reaching the authorized spend ceiling (`%d` nano-USD). Actual spend has been settled with GitPulse Relay.", reserveRes.AuthorizedUSDCeilingNano),
			},
		})
		return
	}

	if runErr != nil {
		if ctx.Err() != nil {
			settleStatus = "timeout"
			settleReason = "job_timeout"
		} else {
			settleStatus = "failed"
			settleReason = "autofix_runner_error"
		}
		publishAutoFix(readToken, checkRunID, CheckRunRequest{
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Auto-Fix: remediation failed",
				Summary: "Auto-fix execution did not produce a verified fix commit; actual spend has been settled and unused credits released.",
			},
		})
		return
	}

	settleStatus = "completed"
	publishAutoFix(readToken, checkRunID, CheckRunRequest{
		Status:     "completed",
		Conclusion: "success",
		Output: CheckRunOutput{
			Title:   "DevCouncil Auto-Fix: verified fix commit pushed",
			Summary: fmt.Sprintf("Pushed verified fix commit `%s` to `refs/heads/%s` and settled metered spend (`%d` nano-USD).", res.FixCommitSHA, headRef, res.ActualSpendNano),
		},
	})
}

func signAutoFixBudgetEnvelope(rootTaskID string, usdCeilingNano uint64, expiresAt time.Time, key [32]byte) (string, error) {
	claims := struct {
		V                      uint32 `json:"v"`
		RootTaskID             string `json:"root_task_id"`
		RemainingDepth         uint32 `json:"remaining_depth"`
		RemainingSpawns        uint32 `json:"remaining_spawns"`
		RemainingVerifications uint32 `json:"remaining_verifications"`
		USDCeilingNano         uint64 `json:"usd_ceiling_nano"`
		ExpiresAtMs            uint64 `json:"expires_at_ms"`
		Issuer                 string `json:"issuer"`
	}{
		V:                      1,
		RootTaskID:             rootTaskID,
		RemainingDepth:         2,
		RemainingSpawns:        4,
		RemainingVerifications: 4,
		USDCeilingNano:         usdCeilingNano,
		ExpiresAtMs:            uint64(max(0, expiresAt.UnixMilli())),
		Issuer:                 "devcouncil-pr-gate",
	}
	raw, err := json.Marshal(claims)
	if err != nil {
		return "", err
	}
	payloadB64 := base64.RawURLEncoding.EncodeToString(raw)
	mac := hmac.New(sha256.New, key[:])
	_, _ = mac.Write([]byte(budgetHMACDomainPrefix))
	_, _ = mac.Write([]byte(payloadB64))
	return budgetEnvelopePrefix + payloadB64 + "." + hex.EncodeToString(mac.Sum(nil)), nil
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

func (s *Server) checkPrivateEntitlement(ctx context.Context, job prGateJob) *CheckRunRequest {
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
		return &req
	}

	entReq := EntitlementRequest{
		HeadSHA:              headSHA,
		InstallationID:       job.installation.ID,
		RepositoryID:         fmt.Sprintf("%d", job.repository.ID),
		RepositoryName:       job.owner + "/" + job.repoName,
		RepositoryOwnerID:    job.repository.Owner.ID,
		RepositoryVisibility: job.repository.NormalizedVisibility(),
	}
	res, err := s.cfg.Entitlements.CheckPrivateRepo(ctx, entReq)
	if err == nil && res.Allowed {
		return nil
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
	return &req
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
