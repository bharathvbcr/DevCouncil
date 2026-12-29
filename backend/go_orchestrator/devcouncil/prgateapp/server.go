package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log/slog"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/repocache"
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
	// checkRunPublishTimeout bounds each step that renders or posts a job's final
	// Check Runs. It is separate from the job timeout, which the job may have
	// spent already.
	checkRunPublishTimeout = 30 * time.Second
)

// RepoCacheCheckoutLeaser refreshes a tenant-isolated warm bare mirror in the
// sandboxed repo-cache service and mints a single-job, short-lived checkout
// lease token for `manvi-review-worker`.
type RepoCacheCheckoutLeaser interface {
	SyncAndLease(ctx context.Context, req repocache.SyncAndLeaseRequest) (repocache.SyncAndLeaseResponse, error)
}

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret              string
	GitHub                     GitHubClient
	Entitlements               EntitlementChecker
	Runner                     Runner
	Notifier                   RelayNotifier
	ReviewDispatcher           ReviewDispatcher
	RepoCache                  RepoCacheCheckoutLeaser
	ReviewCallbackSecret       string
	ReviewCallbackURL          string
	ReviewSigners              dc.ReviewSigners
	ReviewSliceBudget          int
	Scrubber                   *redact.Scrubber
	Deliveries                 *DeliveryCache
	Verdicts                   *VerdictCache
	ToolVersion                string
	RateLimiter                *KeyedRateLimiter
	WorkerCount                int
	QueueCapacity              int
	JobTimeout                 time.Duration
	RateLimitPerMinute         int
	Now                        func() time.Time
	EnableInlineReviewComments bool
	// ReviewDeadline is how long a dispatched Manvi review may take before its
	// check is completed as a failure. Zero means DefaultReviewDeadline.
	ReviewDeadline time.Duration
	// Logger receives operational warnings. Defaults to slog.Default().
	Logger *slog.Logger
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
	// headRef carries the pull request head branch for auto-fix intents, or
	// MergeGroup.HeadRef as a fallback PR-number hint for merge_group jobs.
	headRef         string
	crossRepository bool
	prTitle         string
	prBody          string
	draft           bool
	// run lets a newer push stop this job. Nil for a merge group.
	run *prRun
	// toolVersion is read once, when the job starts, and keys every verdict the
	// job looks up or stores: a tool replaced while the job runs must not file
	// the old tool's result under the new version.
	toolVersion string
}

// Server serves GitHub App webhooks and runs PR Gate analyses asynchronously on
// a bounded worker pool so webhook responses always beat GitHub's 10s timeout.
type Server struct {
	cfg        ServerConfig
	deliveries *DeliveryCache
	verdicts   *VerdictCache
	limiter    *KeyedRateLimiter
	jobTimeout time.Duration

	mu       sync.RWMutex
	closed   bool
	jobs     chan prGateJob
	wg       sync.WaitGroup
	inFlight sync.WaitGroup
	baseCtx  context.Context
	cancel   context.CancelFunc

	runs          *prRegistry
	dispatched    *DeliveryCache // reviews paid for, by reviewDispatchKey
	drafts        draftReviews   // the draft checks those reviews replace, by the same key
	reviewed      *DeliveryCache // checks that show a verified review, by reviewCheckKey
	annotated     *DeliveryCache // results whose annotations were sent, by reviewResultKey
	inlineReviews *inlineReviewMemory
	lastReviewed  *lastReviewedMemory
	reviews       *reviewWatch
	stopWatchdog  chan struct{} // closed when Shutdown begins

	reviewDeadline   time.Duration
	progressInterval time.Duration // zero for the reporter's default; tests shorten it
}

// NewServer constructs a Server and starts its bounded worker pool.
// Call Shutdown(ctx) when stopping the server to drain in-flight jobs cleanly.
func NewServer(cfg ServerConfig) *Server {
	deliveries := cfg.Deliveries
	if deliveries == nil {
		deliveries = NewDeliveryCache(DefaultDeliveryTTL, DefaultDeliveryMaxEntries)
	}
	verdicts := cfg.Verdicts
	if verdicts == nil {
		verdicts = NewVerdictCache(DefaultVerdictTTL, DefaultVerdictMaxEntries)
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

	if cfg.GitHub != nil {
		if _, already := cfg.GitHub.(*ScrubbingGitHubClient); !already {
			cfg.GitHub = &ScrubbingGitHubClient{
				Inner:    cfg.GitHub,
				Scrubber: cfg.Scrubber,
			}
		}
	}
	if cfg.Notifier != nil {
		if _, already := cfg.Notifier.(*ScrubbingRelayNotifier); !already {
			cfg.Notifier = &ScrubbingRelayNotifier{
				Inner:    cfg.Notifier,
				Scrubber: cfg.Scrubber,
			}
		}
	}
	if cfg.ReviewDispatcher != nil {
		if _, already := cfg.ReviewDispatcher.(*ScrubbingReviewDispatcher); !already {
			cfg.ReviewDispatcher = &ScrubbingReviewDispatcher{
				Inner:    cfg.ReviewDispatcher,
				Scrubber: cfg.Scrubber,
			}
		}
	}

	baseCtx, cancel := context.WithCancel(context.Background())
	s := &Server{
		cfg:        cfg,
		deliveries: deliveries,
		verdicts:   verdicts,
		limiter:    limiter,
		jobTimeout: jobTimeout,
		jobs:       make(chan prGateJob, queueCap),
		baseCtx:    baseCtx,
		cancel:     cancel,

		runs:           newPRRegistry(),
		dispatched:     NewDeliveryCache(DefaultDeliveryTTL, DefaultDeliveryMaxEntries),
		reviewed:       NewDeliveryCache(DefaultDeliveryTTL, DefaultDeliveryMaxEntries),
		annotated:      NewDeliveryCache(DefaultDeliveryTTL, DefaultDeliveryMaxEntries),
		inlineReviews:  newInlineReviewMemory(),
		lastReviewed:   newLastReviewedMemory(),
		reviews:        newReviewWatch(),
		stopWatchdog:   make(chan struct{}),
		reviewDeadline: cfg.ReviewDeadline,
	}
	if s.reviewDeadline <= 0 {
		s.reviewDeadline = DefaultReviewDeadline
	}
	if cfg.ReviewDispatcher != nil {
		s.wg.Add(1)
		go s.reviewWatchdogLoop()
	}
	for i := 0; i < workers; i++ {
		s.wg.Add(1)
		go s.workerLoop()
	}
	return s
}

func (s *Server) logger() *slog.Logger {
	if s.cfg.Logger != nil {
		return s.cfg.Logger
	}
	return slog.Default()
}

func (s *Server) now() time.Time {
	if s.cfg.Now != nil {
		return s.cfg.Now()
	}
	return time.Now()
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
		close(s.stopWatchdog)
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

// Handler returns the HTTP handler exposing `GET /healthz`,
// `POST /webhooks/github`, and `POST /callbacks/manvi-review`.
func (s *Server) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", s.handleHealthz)
	mux.HandleFunc("/webhooks/github", s.handleGitHubWebhook)
	mux.HandleFunc(DefaultReviewCallbackPath, s.handleReviewCallback)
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
		prTitle         string
		prBody          string
		draft           bool
		updatedAt       string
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
		if !ev.RequestsRun() {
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
		prTitle = ev.PullRequest.Title
		prBody = ev.PullRequest.Body
		draft = ev.PullRequest.Draft
		updatedAt = ev.PullRequest.UpdatedAt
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
	job := prGateJob{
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
		prTitle:         prTitle,
		prBody:          prBody,
		draft:           draft,
	}
	job.run = newPRRun(s.baseCtx, job, updatedAt)
	if !s.runs.admit(job.run, func() bool { return s.enqueue(job) }) {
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
		s.runs.release(job.run)
		s.inFlight.Done()
	}
}

// currentToolVersion returns the configured version, or asks the runner for the
// version of the tools as they are now, since a binary may be upgraded in place
// under a running server.
func (s *Server) currentToolVersion() string {
	if v := strings.TrimSpace(s.cfg.ToolVersion); v != "" {
		return v
	}
	if provider, ok := s.cfg.Runner.(ToolVersionProvider); ok {
		if v := strings.TrimSpace(provider.ToolVersion()); v != "" {
			return v
		}
	}
	return "default"
}

// publishContext bounds rendering or posting a final Check Run. It derives from
// the server context, not the job's: a job that used up its whole timeout must
// still complete the check it left in_progress, while a forced Shutdown still
// aborts the call.
func (s *Server) publishContext() (context.Context, context.CancelFunc) {
	return context.WithTimeout(s.baseCtx, checkRunPublishTimeout)
}

// processJob runs one job. Only its final Check Runs outlive the job timeout;
// inline reviews, the relay notification and review dispatch keep the job
// context, so they are skipped once it has expired.
//
// A newer push to the pull request ends the job early. Its check is then
// completed as cancelled, and nothing it found is cached, sent or published.
func (s *Server) processJob(job prGateJob) {
	job.toolVersion = s.currentToolVersion()
	ctx, cancel := context.WithTimeout(job.run.context(s.baseCtx), s.jobTimeout)
	defer cancel()

	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.installation.ID, job.repoName)
	if _, superseded := job.run.supersededBy(); superseded {
		return // before it started, so there is no check to end
	}
	if err != nil {
		s.logger().Warn("pull request job dropped: no installation token", "owner", job.owner, "repo", job.repoName, "delivery_id", job.deliveryID, "error", err)
		// Transient GitHub auth failure: clear delivery ID so redelivery retries (C4).
		s.deliveries.Remove(job.deliveryID)
		return
	}

	// Post initial `in_progress` Check Run so GitHub displays live progress while
	// analysis runs asynchronously (C1). Not under the job's context: stopping
	// the job during this call could leave a check nobody knows to complete.
	var checkRunID int64
	progressState := workingProgress(job.headSHA, gateProgressPlan...)
	createCtx, createCancel := s.publishContext()
	if initialResp, initErr := s.cfg.GitHub.CreateCheckRun(createCtx, installToken, job.owner, job.repoName,
		buildInProgressPRGateCheckRun(progressState)); initErr == nil && initialResp != nil {
		checkRunID = initialResp.ID
	}
	createCancel()
	progress := s.startGateProgress(installToken, job, checkRunID, progressState)
	defer progress.Close(context.Background())

	superseded := false
	publishPRGateFinal := func(req CheckRunRequest) {
		progress.Close(context.Background()) // no progress write after the result
		if newer, ok := job.run.supersededBy(); ok {
			superseded = true
			if checkRunID <= 0 {
				return
			}
			req = buildSupersededCheckRun(CheckRunName, "DevCouncil PR Gate", job.headSHA, newer)
		}
		pubCtx, pubCancel := s.publishContext()
		defer pubCancel()
		var postErr error
		if checkRunID > 0 {
			_, postErr = s.cfg.GitHub.UpdateCheckRun(pubCtx, installToken, job.owner, job.repoName, checkRunID, req)
		} else {
			_, postErr = s.cfg.GitHub.CreateCheckRun(pubCtx, installToken, job.owner, job.repoName, req)
		}
		if errors.Is(postErr, errAnnotationsNotConfirmed) {
			s.logger().Warn("pr-gate check completed, but its annotations may be missing", "owner", job.owner, "repo", job.repoName, "check_run_id", checkRunID, "error", postErr)
		} else if postErr != nil {
			// Clear delivery ID on upstream GitHub failure so redelivery can retry (C4).
			s.deliveries.Remove(job.deliveryID)
		}
	}

	publishAuxiliaryCheckRun := func(req CheckRunRequest) {
		pubCtx, pubCancel := s.publishContext()
		defer pubCancel()
		if _, postErr := s.cfg.GitHub.CreateCheckRun(pubCtx, installToken, job.owner, job.repoName, req); postErr != nil {
			s.deliveries.Remove(job.deliveryID)
		}
	}

	// Entitlement gate:
	//   - Public repositories ALWAYS run free and never consult the relay for static gating.
	//   - Private / internal repositories require server-side HMAC-authenticated
	//     entitlement from `gitpulse-relay` and fail closed on denial/error.
	var privateEnt *EntitlementResult
	if !job.repository.IsPublic() {
		entRes, deniedCheck := s.checkPrivateEntitlement(ctx, job)
		if deniedCheck != nil {
			publishPRGateFinal(*deniedCheck)
			if job.eventType == "pull_request" && !job.draft && !superseded {
				s.replaceDraftReviewCheck(installToken, job, s.drafts.markReady(job.reviewKey()), "This repository's entitlement was not confirmed; the "+CheckRunName+" check says why.")
			}
			return
		}
		privateEnt = entRes
	}

	// Discover bounded open sibling PRs on the same base branch before running
	// the ephemeral checkout so CLIRunner can fetch overlapping sibling SHAs
	// before purging installation credentials.
	siblings, inspectedCount, dedupDegraded := s.discoverSiblingPRs(ctx, installToken, job)
	siblingFP := siblingSetFingerprint(siblings, inspectedCount, dedupDegraded, job.eventType, job.pullNumber)

	var (
		prGateReq      CheckRunRequest
		verifyReq      CheckRunRequest
		dedupReq       CheckRunRequest
		reviewSummary  string
		reviewComments []PRReviewComment
	)

	var (
		runReport      *prgate.Report
		shortCircuited bool
	)
	commitKey := VerdictCommitKey{
		InstallationID: job.installation.ID,
		Owner:          job.owner,
		Repo:           job.repoName,
		BaseSHA:        job.baseSHA,
		HeadSHA:        job.headSHA,
		ToolVersion:    job.toolVersion,
	}

	if cached, hit := s.verdicts.GetByCommit(commitKey); hit {
		// Exact (baseSHA, headSHA) verdict hit: skip Stage 2 and Stage 3.
		prGateCopy := cached.PRGate
		runReport = &prGateCopy
		prGateReq = s.buildReportCheckRun(ctx, job.headSHA, cached.PRGate)
		verifyReq = s.buildVerifyCheckRun(ctx, job.headSHA, cached.Verify)

		var dedupReport DedupReport
		if cached.DedupValid && cached.SiblingFingerprint == siblingFP {
			dedupReport = cached.Dedup
			// The commits decide the verdict, but a pull request can move to
			// another branch at the same base commit.
			dedupReport.BaseRef = job.baseRef
			dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, dedupReport)
		} else if len(siblings) == 0 {
			dedupReport = DedupReport{
				BaseRef:           job.baseRef,
				BaseSHA:           job.baseSHA,
				HeadSHA:           job.headSHA,
				TargetPatchID:     cached.Dedup.TargetPatchID,
				InspectedSiblings: inspectedCount,
				FetchedSiblings:   0,
				Degraded:          dedupDegraded,
			}
			dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, dedupReport)
			s.updateCachedDedup(job, commitKey, dedupReport, isDedupReportCacheable(dedupReport), siblingFP)
		} else if dedupRunner, ok := s.cfg.Runner.(DedupOnlyRunner); ok {
			cloneURL := strings.TrimSpace(job.repository.CloneURL)
			if cloneURL == "" {
				cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
			}
			runReq := RunRequest{
				InstallationID:    job.installation.ID,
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
				VerdictCache:      s.verdicts,
				ToolVersion:       job.toolVersion,
				OnStage:           progress.Stage,
			}
			freshDedup, dedupErr := dedupRunner.RunDedupOnly(ctx, runReq)
			renderCtx, renderCancel := s.publishContext()
			defer renderCancel()
			if dedupErr != nil {
				dedupReq = buildDegradedDedupCheckRun(job.headSHA, "PR Dedup evaluation "+runFailureText(dedupErr))
			} else if freshDedup.HasBlockingCollision() {
				shortCircuited = true
				runReport = nil
				prGateReq = s.buildShortCircuitedPRGateCheckRun(renderCtx, job.headSHA, freshDedup)
				verifyReq = s.buildShortCircuitedVerifyCheckRun(renderCtx, job.headSHA, freshDedup)
				dedupReq = s.buildDedupCheckRun(renderCtx, job.headSHA, freshDedup)
			} else {
				dedupReport = freshDedup
				dedupReq = s.buildDedupCheckRun(renderCtx, job.headSHA, dedupReport)
				s.updateCachedDedup(job, commitKey, dedupReport, isDedupReportCacheable(dedupReport), siblingFP)
			}
		} else {
			dedupReport = buildFallbackDedupReport(job, siblings, inspectedCount, dedupDegraded)
			dedupReport.TargetPatchID = cached.Dedup.TargetPatchID
			dedupReq = s.buildDedupCheckRun(ctx, job.headSHA, dedupReport)
			s.updateCachedDedup(job, commitKey, dedupReport, isDedupReportCacheable(dedupReport), siblingFP)
		}
	} else if s.cfg.Runner == nil {
		prGateReq = buildDegradedCheckRun(job.headSHA, "DevCouncil PR Gate runner is not configured")
		verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "DevCouncil Manvi verification runner is not configured")
		dedupReq = buildDegradedDedupCheckRun(job.headSHA, "DevCouncil PR Dedup runner is not configured")
	} else {
		cloneURL := strings.TrimSpace(job.repository.CloneURL)
		if cloneURL == "" {
			cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
		}
		runReq := RunRequest{
			InstallationID:    job.installation.ID,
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
			VerdictCache:      s.verdicts,
			ToolVersion:       job.toolVersion,
			OnStage:           progress.Stage,
		}

		if suiteRunner, ok := s.cfg.Runner.(SuiteRunner); ok {
			suite, runErr := suiteRunner.RunSuite(ctx, runReq)
			renderCtx, renderCancel := s.publishContext()
			defer renderCancel()
			if runErr != nil {
				prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation "+runFailureText(runErr))
				verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification "+runFailureText(runErr))
				dedupReq = buildDegradedDedupCheckRun(job.headSHA, "PR Dedup evaluation "+runFailureText(runErr))
			} else if suite.ShortCircuitedByDedup {
				shortCircuited = true
				prGateReq = s.buildShortCircuitedPRGateCheckRun(renderCtx, job.headSHA, suite.Dedup)
				verifyReq = s.buildShortCircuitedVerifyCheckRun(renderCtx, job.headSHA, suite.Dedup)
				dedupReq = s.buildDedupCheckRun(renderCtx, job.headSHA, suite.Dedup)
			} else {
				if suite.PRGateErr != nil {
					prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				} else {
					suiteReport := suite.PRGate
					runReport = &suiteReport
					prGateReq = s.buildReportCheckRun(renderCtx, job.headSHA, suite.PRGate)
				}
				verifyReq = s.buildVerifyCheckRun(renderCtx, job.headSHA, suite.Verify)
				dedupReq = s.buildDedupCheckRun(renderCtx, job.headSHA, suite.Dedup)

				if suite.PRGateErr == nil && !isPRGateReportDegraded(suite.PRGate) && isVerifyReportCacheable(suite.Verify) {
					blastComplete := suite.BlastComplete && suite.PRGate.Blast.Complete && !suite.PRGate.Blast.Error && len(suite.PRGate.Blast.Degraded) == 0
					var patchKey VerdictPatchKey
					if suite.ExactDiffDigest != "" && blastComplete {
						patchKey = VerdictPatchKey{
							InstallationID:  job.installation.ID,
							Owner:           job.owner,
							Repo:            job.repoName,
							BaseRef:         job.baseRef,
							ExactDiffDigest: suite.ExactDiffDigest,
							ToolVersion:     job.toolVersion,
						}
					}
					var impactedFiles, touchedSymbols []string
					if blastComplete {
						impactedFiles = suite.ImpactedFiles
						touchedSymbols = suite.TouchedSymbols
					}
					s.cacheVerdict(job, commitKey, patchKey, CachedVerdict{
						PRGate:             suite.PRGate,
						Verify:             suite.Verify,
						Dedup:              suite.Dedup,
						DedupValid:         isDedupReportCacheable(suite.Dedup),
						BaseSHA:            job.baseSHA,
						HeadSHA:            job.headSHA,
						ChangedFiles:       suite.Verify.ChangedFiles,
						BlastComplete:      blastComplete,
						ImpactedFiles:      impactedFiles,
						TouchedSymbols:     touchedSymbols,
						SiblingFingerprint: siblingFP,
					})
				}

				reviewSummary = suite.ReviewSummary
				reviewComments = suite.ReviewComments
			}
		} else {
			report, runErr := s.cfg.Runner.Run(ctx, runReq)
			renderCtx, renderCancel := s.publishContext()
			defer renderCancel()
			var derivedVerify VerifyReport
			if runErr != nil {
				prGateReq = buildDegradedCheckRun(job.headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
				verifyReq = buildDegradedVerifyCheckRun(job.headSHA, "Manvi verification failed to complete cleanly; failing closed")
			} else {
				reportCopy := report
				runReport = &reportCopy
				prGateReq = s.buildReportCheckRun(renderCtx, job.headSHA, report)
				derivedVerify = deriveVerifyReportFromPRGate(job.baseSHA, job.headSHA, report)
				verifyReq = s.buildVerifyCheckRun(renderCtx, job.headSHA, derivedVerify)
			}
			// Fallback API-level dedup report when legacy Runner is injected.
			fallbackDedup := buildFallbackDedupReport(job, siblings, inspectedCount, dedupDegraded)
			dedupReq = s.buildDedupCheckRun(renderCtx, job.headSHA, fallbackDedup)

			if runErr == nil && !isPRGateReportDegraded(report) && isVerifyReportCacheable(derivedVerify) {
				s.cacheVerdict(job, commitKey, VerdictPatchKey{}, CachedVerdict{
					PRGate:             report,
					Verify:             derivedVerify,
					Dedup:              fallbackDedup,
					DedupValid:         isDedupReportCacheable(fallbackDedup),
					BaseSHA:            job.baseSHA,
					HeadSHA:            job.headSHA,
					ChangedFiles:       derivedVerify.ChangedFiles,
					SiblingFingerprint: siblingFP,
				})
			}
		}
	}

	// Structured auto-fix intent for failing pull_request Check Runs. Merge-group
	// runs have no pull request branch to fix, and Stage 1 dedup short-circuits
	// require resolving the duplicate/conflicting PR rather than auto-fixing code,
	// so neither emits an intent.
	var intent *AutoFixIntent
	if !shortCircuited && job.eventType == "pull_request" && prGateReq.Conclusion == "failure" {
		built := BuildAutoFixIntent(job, prGateReq, runReport, time.Now())
		intent = &built
	}

	// Phase 1 staged inline review delivery: when EnableInlineReviewComments is
	// false (default), map Manvi review comments into scrubbed CheckRunAnnotation
	// entries capped at MaxCheckRunAnnotations (50) and report any omitted count
	// honestly in the Check Run summary without requiring pull_requests: write.
	var annotated []PRReviewComment
	if !s.cfg.EnableInlineReviewComments {
		annotated = reviewComments
	}
	attachReviewAndIntent(&prGateReq, annotated, intent)

	publishPRGateFinal(prGateReq)
	if superseded {
		return
	}
	publishAuxiliaryCheckRun(verifyReq)
	publishAuxiliaryCheckRun(dedupReq)

	// Phase 2 opt-in native Pull Request Reviews: only runs when the operator
	// explicitly sets EnableInlineReviewComments (which requests pull_requests: write).
	if s.cfg.EnableInlineReviewComments && job.eventType == "pull_request" && job.pullNumber > 0 && (len(reviewComments) > 0 || strings.TrimSpace(reviewSummary) != "") {
		if reviewReq, ok := buildPullRequestReviewRequest(job.headSHA, reviewSummary, reviewComments); ok {
			var lister prgate.ReviewCommentLister
			if list, ok := s.cfg.GitHub.(OwnReviewCommentLister); ok {
				lister = &recordingCommentLister{list: list, token: installToken}
			}
			prepared, shouldPost, prepErr := prgate.PreparePullRequestReview(ctx, lister, job.owner, job.repoName, job.pullNumber, reviewReq, s.cfg.Scrubber)
			if prepErr == nil && shouldPost && len(prepared.Comments) > 0 {
				_, _ = s.cfg.GitHub.CreatePullRequestReview(ctx, installToken, job.owner, job.repoName, job.pullNumber, prepared)
			}
		}
	}

	if intent != nil && s.cfg.Notifier != nil {
		// Best-effort relay notification: never fail Check Run delivery if the
		// optional notification hook is unavailable.
		notifyCtx, notifyCancel := context.WithTimeout(ctx, 10*time.Second)
		_ = s.cfg.Notifier.NotifyAutoFixIntent(notifyCtx, *intent)
		notifyCancel()
	}

	// Metered agentic Manvi PR review dispatch:
	//   - Only for pull_request events that pass Stage 1 deduplication.
	//   - Fail closed on missing entitlement, missing/non-positive budget_envelope,
	//     or missing/invalid egress_consent (zero LLM spend, never fails deterministic checks).
	if job.eventType == "pull_request" && s.cfg.ReviewDispatcher != nil {
		switch {
		case job.draft && !shortCircuited:
			s.postDraftReviewCheck(ctx, installToken, job, privateEnt)
		case job.draft:
		case shortCircuited:
			s.replaceDraftReviewCheck(installToken, job, s.drafts.markReady(job.reviewKey()), "The change duplicates or conflicts with another open pull request.")
		default:
			s.maybeDispatchManviReview(ctx, installToken, job, privateEnt)
		}
	}
}

// cacheVerdict stores a verdict unless a newer push stopped the job, whose
// runner may then have finished early.
func (s *Server) cacheVerdict(job prGateJob, commitKey VerdictCommitKey, patchKey VerdictPatchKey, verdict CachedVerdict) {
	if _, superseded := job.run.supersededBy(); !superseded {
		s.verdicts.Put(commitKey, patchKey, verdict)
	}
}

// updateCachedDedup is cacheVerdict for the dedup part of a cached verdict.
func (s *Server) updateCachedDedup(job prGateJob, commitKey VerdictCommitKey, dedup DedupReport, valid bool, siblingFP string) {
	if _, superseded := job.run.supersededBy(); !superseded {
		s.verdicts.UpdateDedup(commitKey, dedup, valid, siblingFP)
	}
}

// reviewDispatchKey identifies one paid review: this change, on this pull request.
func reviewDispatchKey(installationID int64, owner, repo string, pullNumber int, baseSHA, headSHA string) string {
	return fmt.Sprintf("%d:%s/%s#%d:%s..%s", installationID, strings.ToLower(owner), strings.ToLower(repo), pullNumber, baseSHA, headSHA)
}

func (j prGateJob) reviewKey() string {
	return reviewDispatchKey(j.installation.ID, j.owner, j.repoName, j.pullNumber, j.baseSHA, j.headSHA)
}

// resolveLastReviewedSHA returns the last head of this pull request whose review
// passed, or "" when none is known, which asks for a full review. A head reviewed
// against another base branch does not count: files that only the new base brings
// in were not part of that review. If the same branch only moved on, it does,
// because what the head took over from it is in the new range. The `before`
// commit of a `synchronize` webhook is no substitute: it was pushed, but its
// review may have failed, been skipped or still be running, and what it changed
// would then never be reviewed. review is the reviewDispatchKey of the review that
// now starts.
func (s *Server) resolveLastReviewedSHA(job prGateJob, review string) string {
	if job.pullNumber > 0 {
		key := prKey{
			installationID: job.installation.ID,
			repo:           strings.ToLower(job.owner + "/" + job.repoName),
			number:         job.pullNumber,
		}
		if recorded := s.lastReviewed.begin(key, review); gitrev.IsSHA40(recorded.sha) && recorded.baseRef == job.baseRef && recorded.sha != job.headSHA && recorded.sha != job.baseSHA {
			return recorded.sha
		}
	}
	return ""
}

func (s *Server) maybeDispatchManviReview(ctx context.Context, installToken string, job prGateJob, privateEnt *EntitlementResult) {
	draftCheck := s.drafts.markReady(job.reviewKey())
	reviewEnt := s.resolveReviewEntitlement(ctx, job, privateEnt)
	if !reviewEnt.IsAuthorized() {
		s.replaceDraftReviewCheck(installToken, job, draftCheck, "Paid reviews are not available to this repository now.")
		return
	}

	// One change is paid for once: reopening a pull request, or a redelivery,
	// finds the review already running or done. Anything that keeps the review
	// from producing a result clears the record, so it can be tried again.
	dispatchKey := job.reviewKey()
	if s.dispatched.SeenOrRecord(dispatchKey) {
		return
	}
	dispatched := false
	defer func() {
		if !dispatched {
			s.dispatched.Remove(dispatchKey)
		}
	}()
	// skip tells an installation that pays for reviews why there is none. The
	// job may have run out of time, so it posts under a context of its own.
	skip := func(reason string, cause error) {
		if _, superseded := job.run.supersededBy(); superseded {
			return
		}
		s.logger().Warn("manvi review not started", "owner", job.owner, "repo", job.repoName, "pull_number", job.pullNumber, "reason", reason, "error", cause)
		pubCtx, pubCancel := s.publishContext()
		defer pubCancel()
		_, _ = s.cfg.GitHub.CreateCheckRun(pubCtx, installToken, job.owner, job.repoName, buildSkippedManviReviewCheckRun(job.headSHA, reason))
	}

	cloneURL := strings.TrimSpace(job.repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}
	runReq := RunRequest{
		InstallationID: job.installation.ID,
		Owner:          job.owner,
		Repo:           job.repoName,
		CloneURL:       cloneURL,
		InstallToken:   installToken,
		BaseRef:        job.baseRef,
		BaseSHA:        job.baseSHA,
		HeadSHA:        job.headSHA,
		PullNumber:     job.pullNumber,
		EventType:      job.eventType,
		Private:        !job.repository.IsPublic(),
		VerdictCache:   s.verdicts,
		ToolVersion:    job.toolVersion,
	}

	lastReviewedSHA := s.resolveLastReviewedSHA(job, dispatchKey)

	var (
		devMapSlices []ReviewDispatchDevMapSlice
		changedFiles []string
	)
	if sliceRunner, ok := s.cfg.Runner.(ReviewSliceRunner); ok {
		budget := s.cfg.ReviewSliceBudget
		if budget <= 0 {
			budget = DefaultReviewSliceBudget
		}
		sliceSince := job.baseSHA
		if lastReviewedSHA != "" {
			sliceSince = lastReviewedSHA
		}
		sliceArtifact, err := sliceRunner.RunReviewSlice(ctx, runReq, devmap.SlicePROptions{
			Since:           sliceSince,
			ExpectedHeadSHA: job.headSHA,
			Budget:          budget,
		})
		if sliceSince != job.baseSHA && (err != nil || !sliceIsReadable(sliceArtifact)) {
			// Force-push or unreachable last_reviewed_sha: fall back cleanly to full base..head slice.
			lastReviewedSHA = ""
			sliceArtifact, err = sliceRunner.RunReviewSlice(ctx, runReq, devmap.SlicePROptions{
				Since:           job.baseSHA,
				ExpectedHeadSHA: job.headSHA,
				Budget:          budget,
			})
		}
		if err != nil {
			// Fail closed on slice build error: skip dispatch so zero LLM spend occurs.
			skip("The change could not be mapped for the reviewers.", err)
			return
		}
		devMapSlices = BuildReviewDispatchSlices(sliceArtifact)
		changedFiles = sliceChangedFiles(sliceArtifact)
	}

	var (
		checkoutLeaseToken     string
		checkoutLeaseExpiresAt string
	)
	if s.cfg.RepoCache != nil {
		leaseResp, leaseErr := s.cfg.RepoCache.SyncAndLease(ctx, repocache.SyncAndLeaseRequest{
			JobID:          job.deliveryID,
			InstallationID: job.installation.ID,
			Owner:          job.owner,
			Repo:           job.repoName,
			CloneURL:       cloneURL,
			InstallToken:   installToken,
			BaseSHA:        job.baseSHA,
			HeadSHA:        job.headSHA,
		})
		if leaseErr != nil || strings.TrimSpace(leaseResp.LeaseToken) == "" {
			// Fail closed: do not dispatch metered review without a valid
			// checkout lease token when a repo-cache service is configured.
			skip("A checkout for the reviewers could not be prepared.", leaseErr)
			return
		}
		checkoutLeaseToken = strings.TrimSpace(leaseResp.LeaseToken)
		checkoutLeaseExpiresAt = strings.TrimSpace(leaseResp.ExpiresAt)
	}

	// Last look before spending money. A push whose event is late or lost has
	// not stopped this job. If GitHub does not say, review anyway: the cost is
	// one review of an old commit, not a current one left unreviewed.
	if head, err := s.pullRequestHeadSHA(ctx, installToken, job.owner, job.repoName, job.pullNumber); err == nil && head != job.headSHA {
		return
	}
	if _, superseded := job.run.supersededBy(); superseded {
		return
	}

	// Its own context, as for the pr-gate check.
	createCtx, createCancel := s.publishContext()
	reviewCheckResp, err := s.cfg.GitHub.CreateCheckRun(createCtx, installToken, job.owner, job.repoName, buildInProgressManviReviewCheckRun(job.headSHA))
	createCancel()
	if err != nil || reviewCheckResp == nil {
		// Fail closed: do not dispatch metered review if Check Run creation fails.
		return
	}

	dispatchReq := ReviewDispatchRequest{
		Schema:                 ReviewDispatchSchema,
		JobID:                  job.deliveryID,
		InstallationID:         job.installation.ID,
		CheckRunID:             reviewCheckResp.ID,
		Owner:                  job.owner,
		Repo:                   job.repoName,
		PullNumber:             job.pullNumber,
		BaseSHA:                job.baseSHA,
		HeadSHA:                job.headSHA,
		LastReviewedSHA:        lastReviewedSHA,
		HeadRef:                job.headRef,
		IsCrossRepository:      job.crossRepository,
		Title:                  job.prTitle,
		Description:            job.prBody,
		DevMapSlices:           devMapSlices,
		CheckoutLeaseToken:     checkoutLeaseToken,
		CheckoutLeaseExpiresAt: checkoutLeaseExpiresAt,
		BudgetEnvelope:         reviewEnt.BudgetEnvelope,
		EgressConsent:          reviewEnt.EgressConsent,
		CallbackURL:            strings.TrimSpace(s.cfg.ReviewCallbackURL),
		DispatchedAt:           s.now().UTC().Format(time.RFC3339),
	}

	// Before sending, because the result can arrive before DispatchReview returns.
	pending := &pendingReview{
		installationID:  job.installation.ID,
		owner:           job.owner,
		repo:            job.repoName,
		headSHA:         job.headSHA,
		checkRunID:      reviewCheckResp.ID,
		dispatchKey:     dispatchKey,
		lastReviewedSHA: lastReviewedSHA,
		baseRef:         job.baseRef,
		changedFiles:    changedFiles,
		due:             s.now().Add(s.reviewDeadline),
	}
	s.reviews.add(pending)

	dispatchCtx, dispatchCancel := context.WithTimeout(ctx, 15*time.Second)
	defer dispatchCancel()
	if err := s.cfg.ReviewDispatcher.DispatchReview(dispatchCtx, dispatchReq); err != nil {
		// Fail closed: update Check Run so it does not remain stuck in_progress.
		// The dispatch may have failed because the job timed out during it.
		pending.mu.Lock()
		defer pending.mu.Unlock()
		if pending.done {
			dispatched = true // the relay had it after all, and it is finished
			return
		}
		pubCtx, pubCancel := s.publishContext()
		defer pubCancel()
		checkReq := buildFailedManviReviewCheckRun(s.newReviewCleaner(pubCtx), job.headSHA, "failed to dispatch metered review to gitpulse-relay")
		if newer, ok := job.run.supersededBy(); ok {
			checkReq = buildSupersededCheckRun(ManviReviewCheckRunName, "DevCouncil Manvi Review", job.headSHA, newer)
		}
		if _, err := s.cfg.GitHub.UpdateCheckRun(pubCtx, installToken, job.owner, job.repoName, reviewCheckResp.ID, checkReq); err != nil {
			return // still watched, so the watchdog completes it
		}
		pending.done = true
		s.reviews.remove(pending)
		return
	}
	dispatched = true
}

func (s *Server) resolveReviewEntitlement(ctx context.Context, job prGateJob, privateEnt *EntitlementResult) *ReviewEntitlement {
	if privateEnt != nil && privateEnt.Review != nil {
		return privateEnt.Review
	}
	if s.cfg.Entitlements == nil {
		return nil
	}
	reviewChecker, ok := s.cfg.Entitlements.(ReviewEntitlementChecker)
	if !ok {
		return nil
	}
	// For private repos that already checked CheckPrivateRepo with RequestReview: true
	// and received no review entitlement, do not issue a redundant relay call.
	if privateEnt != nil {
		return nil
	}
	entReq := EntitlementRequest{
		HeadSHA:              job.headSHA,
		InstallationID:       job.installation.ID,
		RepositoryID:         fmt.Sprintf("%d", job.repository.ID),
		RepositoryName:       job.owner + "/" + job.repoName,
		RepositoryOwnerID:    job.repository.Owner.ID,
		RepositoryVisibility: job.repository.NormalizedVisibility(),
		RequestReview:        true,
	}
	entCtx, cancel := context.WithTimeout(ctx, 15*time.Second)
	defer cancel()
	res, err := reviewChecker.CheckReviewEntitlement(entCtx, entReq)
	if err != nil {
		return nil
	}
	return &res
}

func buildFallbackDedupReport(job prGateJob, siblings []SiblingPR, inspectedCount int, dedupDegraded []string) DedupReport {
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
	return fallbackDedup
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
		if targetPR.HasRenames {
			oldPaths, renameErr := s.renamedFromPaths(ctx, token, job, job.pullNumber)
			if renameErr != nil {
				degraded = append(degraded, "list_target_pr_files_failed")
			}
			for _, path := range oldPaths {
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
		for _, path := range previousPaths(targetFiles) {
			targetSet[path] = struct{}{}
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
		shared := sharedPaths(pr.Files, targetSet)
		// Only a sibling that is not already selected needs the extra request.
		if len(shared) == 0 && pr.HasRenames {
			oldPaths, renameErr := s.renamedFromPaths(ctx, token, job, pr.Number)
			if renameErr != nil {
				degraded = append(degraded, fmt.Sprintf("list_sibling_pr_files_failed_pr_%d", pr.Number))
			}
			shared = sharedPaths(oldPaths, targetSet)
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

func (s *Server) checkPrivateEntitlement(ctx context.Context, job prGateJob) (*EntitlementResult, *CheckRunRequest) {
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
		return nil, &req
	}

	entReq := EntitlementRequest{
		HeadSHA:              headSHA,
		InstallationID:       job.installation.ID,
		RepositoryID:         fmt.Sprintf("%d", job.repository.ID),
		RepositoryName:       job.owner + "/" + job.repoName,
		RepositoryOwnerID:    job.repository.Owner.ID,
		RepositoryVisibility: job.repository.NormalizedVisibility(),
		RequestReview:        s.cfg.ReviewDispatcher != nil,
	}
	res, err := s.cfg.Entitlements.CheckPrivateRepo(ctx, entReq)
	if err == nil && res.Allowed {
		return &res, nil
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
	return nil, &req
}

func (s *Server) buildReportCheckRun(ctx context.Context, headSHA string, report prgate.Report) CheckRunRequest {
	rendered, err := prgate.RenderScrubbed(ctx, report, s.cfg.Scrubber)
	if err != nil {
		// Fail closed if egress scrubbing itself fails: never leak unscrubbed output,
		// never publish annotations, and never report success when egress scrubbing failed.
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
		}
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

func (s *Server) buildShortCircuitedPRGateCheckRun(ctx context.Context, headSHA string, dedup DedupReport) CheckRunRequest {
	summary := formatShortCircuitSummary("DevCouncil PR Gate", CheckRunName, headSHA, dedup)
	scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
	if err != nil {
		return CheckRunRequest{
			Name:       CheckRunName,
			HeadSHA:    headSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil PR Gate: blocked by Stage 1 PR Dedup collision (failing closed)",
				Summary: "PR Gate evaluation skipped due to a blocking Stage 1 PR Dedup collision; failing closed.",
			},
		}
	}
	return CheckRunRequest{
		Name:       CheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral or success
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: blocked by Stage 1 PR Dedup collision",
			Summary: enforceMaxSummaryBytes(scrubbed),
		},
	}
}

func formatShortCircuitSummary(heading, checkName, headSHA string, dedup DedupReport) string {
	var b strings.Builder
	fmt.Fprintf(&b, "### %s\n\n", heading)
	fmt.Fprintf(&b, "- **Outcome:** `failure` (`%s`, short-circuited by `%s`)\n", sanitizeCode(checkName), DedupCheckRunName)
	if len(headSHA) >= 12 {
		fmt.Fprintf(&b, "- **Commit:** `%s`\n", headSHA[:12])
	}
	var dupPRs, conflictPRs []string
	for _, ov := range dedup.Overlaps {
		if ov.DuplicatePatch {
			dupPRs = append(dupPRs, fmt.Sprintf("#%d", ov.Number))
		}
		if ov.HasConflict {
			conflictPRs = append(conflictPRs, fmt.Sprintf("#%d", ov.Number))
		}
	}
	if len(dupPRs) > 0 {
		fmt.Fprintf(&b, "- **Duplicate patch sibling PR(s):** %s\n", strings.Join(dupPRs, ", "))
	}
	if len(conflictPRs) > 0 {
		fmt.Fprintf(&b, "- **3-way merge conflict sibling PR(s):** %s\n", strings.Join(conflictPRs, ", "))
	}
	fmt.Fprintf(&b, "\nVerification and DevMap indexing were skipped because Stage 1 (`%s`) detected a blocking collision. Resolve the collision and push a new commit to re-run all checks.\n", DedupCheckRunName)
	return b.String()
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

// attachReviewAndIntent adds the review annotations and the auto-fix intent, each
// optional, to the PR Gate Check Run. The intent comes last: it shortens the
// summary to fit itself, and text added after it would push its end past the cap.
func attachReviewAndIntent(req *CheckRunRequest, comments []PRReviewComment, intent *AutoFixIntent) {
	appendReviewCommentAnnotations(req, comments)
	if intent != nil {
		req.Output.Summary = AppendAutoFixIntentSummary(req.Output.Summary, *intent)
	}
}

// appendReviewCommentAnnotations maps Manvi PR review comments into Phase 1
// Check Run annotations capped at MaxCheckRunAnnotations (50) and puts an
// honest omission notice at the start of the Check Run summary whenever comments
// exceed the remaining annotation budget. An oversized summary loses its end.
func appendReviewCommentAnnotations(req *CheckRunRequest, comments []PRReviewComment) {
	if req == nil || len(comments) == 0 {
		return
	}
	omitted := 0
	for _, c := range comments {
		if err := gitrev.CheckRepoPath(c.Path); err != nil {
			omitted++
			continue
		}
		if len(req.Output.Annotations) >= MaxCheckRunAnnotations {
			omitted++
			continue
		}
		line := c.Line
		if line <= 0 {
			line = 1
		}
		level := "warning"
		switch strings.ToLower(strings.TrimSpace(c.Severity)) {
		case "error", "failure", "high", "critical", "blocker":
			level = "failure"
		case "notice", "info", "low", "nit":
			level = "notice"
		}
		title := "manvi/review"
		if sev := sanitizeCode(c.Severity); sev != "" && sev != "unknown" {
			title = "manvi/" + sev
		}
		msg := boundedLine(c.Body, 5*maxReviewAnnotationBytes)
		if msg == "" {
			msg = "Manvi PR review comment"
		}
		req.Output.Annotations = append(req.Output.Annotations, CheckRunAnnotation{
			Path:            c.Path,
			StartLine:       line,
			EndLine:         line,
			AnnotationLevel: level,
			Title:           title,
			Message:         msg,
		})
	}
	if omitted > 0 {
		notice := fmt.Sprintf("_Note: %d additional Manvi inline review comment(s) were omitted from Check Run annotations due to the %d-annotation limit or invalid paths._\n\n", omitted, MaxCheckRunAnnotations)
		req.Output.Summary = notice + req.Output.Summary
	}
}

// buildPullRequestReviewRequest builds a Phase 2 Pull Request review payload
// from Manvi PR review comments. Only valid repo paths with positive line
// numbers are included, bounded by MaxPullRequestReviewComments.
func buildPullRequestReviewRequest(headSHA, summary string, comments []PRReviewComment) (PullRequestReviewRequest, bool) {
	if !gitrev.IsSHA40(headSHA) || len(comments) == 0 {
		return PullRequestReviewRequest{}, false
	}
	out := make([]PullRequestReviewComment, 0, len(comments))
	omitted := 0
	for _, c := range comments {
		if err := gitrev.CheckRepoPath(c.Path); err != nil || c.Line <= 0 {
			omitted++
			continue
		}
		body := strings.TrimSpace(c.Body)
		if body == "" {
			omitted++
			continue
		}
		if len(out) >= MaxPullRequestReviewComments {
			omitted++
			continue
		}
		out = append(out, PullRequestReviewComment{
			Path:        c.Path,
			Line:        c.Line,
			Side:        "RIGHT",
			Severity:    c.Severity,
			Body:        body,
			Fingerprint: prgate.FindingFingerprint(c.Path, c.Category, c.Quote),
		})
	}
	if len(out) == 0 {
		return PullRequestReviewRequest{}, false
	}
	reviewBody := strings.TrimSpace(summary)
	if reviewBody == "" {
		reviewBody = "Manvi automated pull request review."
	}
	if omitted > 0 {
		// First, because an oversized body loses its end.
		reviewBody = fmt.Sprintf("_Note: %d additional review comment(s) were omitted due to limits or invalid paths._\n\n", omitted) + reviewBody
	}
	return PullRequestReviewRequest{
		CommitID: headSHA,
		Event:    "COMMENT",
		Body:     reviewBody,
		Comments: out,
	}, true
}

func sanitizeAnnotationText(raw string) string { return boundedLine(raw, 240) }

// boundedLine replaces control characters and cuts raw after about limit bytes.
func boundedLine(raw string, limit int) string {
	var b strings.Builder
	for _, r := range raw {
		if b.Len() >= limit {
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
