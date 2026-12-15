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
	Notifier           RelayNotifier
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	IndexStore         PRIndexStore
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
}

type prGateJob struct {
	deliveryID      string
	eventType       string // "pull_request" | "merge_group"
	kind            string // IndexKindPullRequest or IndexKindMergeGroup
	baseRef         string
	baseSHA         string
	headSHA         string
	headRef         string // PR head branch ref or merge_group head_ref
	pullNumber      int
	crossRepository bool
	repository      RepositoryBody
	installation    InstallationRef
	owner           string
	repoName        string
	entryKey        string
	entryGen        uint64
}

// Server serves GitHub App webhooks and runs PR Gate analyses asynchronously on
// a bounded worker pool so webhook responses always beat GitHub's 10s timeout.
type Server struct {
	cfg        ServerConfig
	deliveries *DeliveryCache
	limiter    *KeyedRateLimiter
	indexStore PRIndexStore
	jobTimeout time.Duration

	mu       sync.RWMutex
	closed   bool
	jobs     chan prGateJob
	wg       sync.WaitGroup
	inFlight sync.WaitGroup
	baseCtx  context.Context
	cancel   context.CancelFunc

	genMu    sync.Mutex
	entryGen map[string]uint64

	branchMu    sync.Mutex
	branchLocks map[string]*sync.Mutex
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
	indexStore := cfg.IndexStore
	if indexStore == nil {
		indexStore, _ = NewFilePRIndexStore("", DefaultIndexTTL)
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
		limiter:     limiter,
		indexStore:  indexStore,
		jobTimeout:  jobTimeout,
		jobs:        make(chan prGateJob, queueCap),
		baseCtx:     baseCtx,
		cancel:      cancel,
		entryGen:    make(map[string]uint64),
		branchLocks: make(map[string]*sync.Mutex),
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
	switch eventType {
	case "ping":
		writeJSON(w, http.StatusOK, map[string]string{"status": "pong"})
		return
	case "pull_request":
		s.handlePullRequestWebhook(w, r, body, deliveryID)
		return
	case "merge_group":
		s.handleMergeGroupWebhook(w, r, body, deliveryID)
		return
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
		return
	}
}

func (s *Server) handlePullRequestWebhook(w http.ResponseWriter, r *http.Request, body []byte, deliveryID string) {
	var ev PullRequestEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}

	switch ev.Action {
	case "opened", "synchronize", "reopened", "closed":
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
		return
	}

	owner, repoName, ok := resolveOwnerRepo(ev.Repository)
	if !ok {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
		return
	}
	if ev.Installation.ID <= 0 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
		return
	}

	if ev.Action == "closed" {
		prNum := ev.PullRequest.Number
		if prNum == 0 {
			prNum = ev.Number
		}
		if prNum <= 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_pr_number"})
			return
		}
		if s.deliveries.SeenOrRecord(deliveryID) {
			w.Header().Set("X-DevCouncil-Duplicate", "true")
			writeJSON(w, http.StatusOK, map[string]any{
				"status":      "duplicate_ignored",
				"duplicate":   true,
				"delivery_id": deliveryID,
			})
			return
		}
		if s.indexStore != nil {
			s.advanceEntryGen(indexEntryKey(ev.Repository.ID, IndexKindPullRequest, prNum, ""))
			if err := s.indexStore.DeletePR(r.Context(), ev.Repository.ID, prNum); err != nil {
				s.deliveries.Remove(deliveryID)
				writeJSON(w, http.StatusInternalServerError, map[string]string{"error": "index_evict_failed"})
				return
			}
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "evicted",
			"delivery_id": deliveryID,
			"pr_number":   prNum,
		})
		return
	}

	if !gitrev.IsSHA40(ev.PullRequest.Base.SHA) || !gitrev.IsSHA40(ev.PullRequest.Head.SHA) {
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

	prNum := ev.PullRequest.Number
	if prNum == 0 {
		prNum = ev.Number
	}
	entryKey := indexEntryKey(ev.Repository.ID, IndexKindPullRequest, prNum, ev.PullRequest.Head.SHA)
	entryGen := s.advanceEntryGen(entryKey)

	// Enqueue onto bounded worker pool and return 202 Accepted immediately (C1).
	if !s.enqueue(prGateJob{
		deliveryID:      deliveryID,
		eventType:       "pull_request",
		kind:            IndexKindPullRequest,
		baseRef:         normalizeBaseRef(ev.PullRequest.Base.Ref),
		baseSHA:         ev.PullRequest.Base.SHA,
		headSHA:         ev.PullRequest.Head.SHA,
		headRef:         strings.TrimSpace(ev.PullRequest.Head.Ref),
		pullNumber:      prNum,
		crossRepository: ev.IsCrossRepository(),
		repository:      ev.Repository,
		installation:    ev.Installation,
		owner:           owner,
		repoName:        repoName,
		entryKey:        entryKey,
		entryGen:        entryGen,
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

func (s *Server) handleMergeGroupWebhook(w http.ResponseWriter, r *http.Request, body []byte, deliveryID string) {
	var ev MergeGroupEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}

	switch ev.Action {
	case "checks_requested", "destroyed":
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
		return
	}

	owner, repoName, ok := resolveOwnerRepo(ev.Repository)
	if !ok {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
		return
	}
	if ev.Installation.ID <= 0 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
		return
	}

	if ev.Action == "destroyed" {
		if !gitrev.IsSHA40(ev.MergeGroup.HeadSHA) {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
			return
		}
		if s.deliveries.SeenOrRecord(deliveryID) {
			w.Header().Set("X-DevCouncil-Duplicate", "true")
			writeJSON(w, http.StatusOK, map[string]any{
				"status":      "duplicate_ignored",
				"duplicate":   true,
				"delivery_id": deliveryID,
			})
			return
		}
		if s.indexStore != nil {
			s.advanceEntryGen(indexEntryKey(ev.Repository.ID, IndexKindMergeGroup, 0, ev.MergeGroup.HeadSHA))
			if err := s.indexStore.DeleteMergeGroup(r.Context(), ev.Repository.ID, ev.MergeGroup.HeadSHA); err != nil {
				s.deliveries.Remove(deliveryID)
				writeJSON(w, http.StatusInternalServerError, map[string]string{"error": "index_evict_failed"})
				return
			}
		}
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "evicted",
			"delivery_id": deliveryID,
			"head_sha":    ev.MergeGroup.HeadSHA,
		})
		return
	}

	if !gitrev.IsSHA40(ev.MergeGroup.BaseSHA) || !gitrev.IsSHA40(ev.MergeGroup.HeadSHA) {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
		return
	}
	if s.cfg.GitHub == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "github_client_unconfigured"})
		return
	}

	if s.deliveries.SeenOrRecord(deliveryID) {
		w.Header().Set("X-DevCouncil-Duplicate", "true")
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "duplicate_ignored",
			"duplicate":   true,
			"delivery_id": deliveryID,
		})
		return
	}

	rateKey := fmt.Sprintf("%d:%s/%s", ev.Installation.ID, owner, repoName)
	if !s.limiter.Allow(rateKey) {
		s.deliveries.Remove(deliveryID)
		w.Header().Set("Retry-After", "60")
		writeJSON(w, http.StatusTooManyRequests, map[string]string{"error": "rate_limited"})
		return
	}

	entryKey := indexEntryKey(ev.Repository.ID, IndexKindMergeGroup, 0, ev.MergeGroup.HeadSHA)
	entryGen := s.advanceEntryGen(entryKey)

	if !s.enqueue(prGateJob{
		deliveryID:   deliveryID,
		eventType:    "merge_group",
		kind:         IndexKindMergeGroup,
		baseRef:      normalizeBaseRef(ev.MergeGroup.BaseRef),
		baseSHA:      ev.MergeGroup.BaseSHA,
		headSHA:      ev.MergeGroup.HeadSHA,
		headRef:      strings.TrimSpace(ev.MergeGroup.HeadRef),
		repository:   ev.Repository,
		installation: ev.Installation,
		owner:        owner,
		repoName:     repoName,
		entryKey:     entryKey,
		entryGen:     entryGen,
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

func resolveOwnerRepo(repo RepositoryBody) (string, string, bool) {
	owner, repoName, ok := splitOwnerRepo(repo.FullName)
	if !ok {
		owner = strings.TrimSpace(repo.Owner.Login)
		repoName = strings.TrimSpace(repo.Name)
	}
	if owner == "" || repoName == "" {
		return "", "", false
	}
	return owner, repoName, true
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

	isMergeGroup := job.kind == IndexKindMergeGroup || job.eventType == "merge_group"

	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.installation.ID, job.repoName)
	if err != nil {
		// Transient GitHub auth failure: clear delivery ID so redelivery retries (C4).
		s.deliveries.Remove(job.deliveryID)
		return
	}

	// Post initial `in_progress` Check Run so GitHub displays live progress while
	// analysis runs asynchronously (C1).
	inProgressTitle := "DevCouncil PR Gate: running verification"
	inProgressSummary := "Static verification (secret scan, anti-stub rigor, DevMap blast qualification) is in progress."
	if isMergeGroup {
		inProgressTitle = "DevCouncil PR Gate: running merge queue verification"
		inProgressSummary = "Merge queue verification (static gate, merge-tree conflict check, DevMap symbol collision gate) is in progress."
	}
	var checkRunID int64
	if initialResp, initErr := s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, CheckRunRequest{
		Name:    CheckRunName,
		HeadSHA: job.headSHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title:   inProgressTitle,
			Summary: inProgressSummary,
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

	if s.cfg.Runner == nil {
		prGateReq := buildDegradedCheckRun(job.headSHA, "DevCouncil PR Gate runner is not configured")
		verifyReq := buildDegradedVerifyCheckRun(job.headSHA, "DevCouncil Manvi verification runner is not configured")
		dedupReq := buildDegradedDedupCheckRun(job.headSHA, "DevCouncil PR Dedup runner is not configured")
		s.finalizeAndNotify(ctx, job, isMergeGroup, prGateReq, nil, publishPRGateFinal)
		publishAuxiliaryCheckRun(verifyReq)
		publishAuxiliaryCheckRun(dedupReq)
		return
	}

	cloneURL := strings.TrimSpace(job.repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}

	if isMergeGroup {
		if extRunner, ok := s.cfg.Runner.(ExtendedRunner); ok {
			s.processMergeGroupJob(ctx, job, extRunner, installToken, cloneURL, publishPRGateFinal)
			return
		}
		if suiteRunner, ok := s.cfg.Runner.(SuiteRunner); ok {
			s.processSuiteJob(ctx, job, suiteRunner, installToken, cloneURL, isMergeGroup, publishPRGateFinal, publishAuxiliaryCheckRun)
			return
		}
		publishPRGateFinal(buildDegradedCheckRun(job.headSHA, "Merge queue verification requires an ExtendedRunner capable of conflict and symbol collision analysis; failing closed"))
		return
	}

	if extRunner, ok := s.cfg.Runner.(ExtendedRunner); ok {
		s.processPullRequestExtendedJob(ctx, job, extRunner, installToken, cloneURL, publishPRGateFinal)
		return
	}
	if suiteRunner, ok := s.cfg.Runner.(SuiteRunner); ok {
		s.processSuiteJob(ctx, job, suiteRunner, installToken, cloneURL, isMergeGroup, publishPRGateFinal, publishAuxiliaryCheckRun)
		return
	}
	s.processLegacyPullRequestJob(ctx, job, installToken, cloneURL, publishPRGateFinal, publishAuxiliaryCheckRun)
}

func (s *Server) finalizeAndNotify(
	ctx context.Context,
	job prGateJob,
	isMergeGroup bool,
	prGateReq CheckRunRequest,
	runReport *prgate.Report,
	publishPRGateFinal func(CheckRunRequest),
) {
	// Structured auto-fix intent for failing pull_request Check Runs. Merge-group
	// runs have no pull request branch to fix, so they never emit an intent.
	var intent *AutoFixIntent
	if !isMergeGroup && prGateReq.Conclusion == "failure" {
		built := BuildAutoFixIntent(job, prGateReq, runReport, time.Now())
		prGateReq.Output.Summary = AppendAutoFixIntentSummary(prGateReq.Output.Summary, built)
		intent = &built
	}
	publishPRGateFinal(prGateReq)
	if intent != nil && s.cfg.Notifier != nil {
		// Best-effort relay notification: never fail Check Run delivery if the
		// optional notification hook is unavailable.
		notifyCtx, notifyCancel := context.WithTimeout(ctx, 10*time.Second)
		_ = s.cfg.Notifier.NotifyAutoFixIntent(notifyCtx, *intent)
		notifyCancel()
	}
}

func (s *Server) processSuiteJob(
	ctx context.Context,
	job prGateJob,
	suiteRunner SuiteRunner,
	installToken, cloneURL string,
	isMergeGroup bool,
	publishPRGateFinal func(CheckRunRequest),
	publishAuxiliaryCheckRun func(CheckRunRequest),
) {
	siblings, inspectedCount, dedupDegraded := s.discoverSiblingPRs(ctx, installToken, job)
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
		EventKind:         job.kind,
		Private:           !job.repository.IsPublic(),
		Siblings:          siblings,
		InspectedSiblings: inspectedCount,
		DedupDegraded:     dedupDegraded,
	}

	var (
		prGateReq CheckRunRequest
		verifyReq CheckRunRequest
		dedupReq  CheckRunRequest
		runReport *prgate.Report
	)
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

	s.finalizeAndNotify(ctx, job, isMergeGroup, prGateReq, runReport, publishPRGateFinal)
	publishAuxiliaryCheckRun(verifyReq)
	publishAuxiliaryCheckRun(dedupReq)
}

func (s *Server) processLegacyPullRequestJob(
	ctx context.Context,
	job prGateJob,
	installToken, cloneURL string,
	publishPRGateFinal func(CheckRunRequest),
	publishAuxiliaryCheckRun func(CheckRunRequest),
) {
	siblings, inspectedCount, dedupDegraded := s.discoverSiblingPRs(ctx, installToken, job)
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
		EventKind:         job.kind,
		Private:           !job.repository.IsPublic(),
		Siblings:          siblings,
		InspectedSiblings: inspectedCount,
		DedupDegraded:     dedupDegraded,
	}

	var (
		prGateReq CheckRunRequest
		verifyReq CheckRunRequest
		runReport *prgate.Report
	)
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
	dedupReq := s.buildDedupCheckRun(ctx, job.headSHA, fallbackDedup)

	s.finalizeAndNotify(ctx, job, false, prGateReq, runReport, publishPRGateFinal)
	publishAuxiliaryCheckRun(verifyReq)
	publishAuxiliaryCheckRun(dedupReq)
}

func (s *Server) advanceEntryGen(key string) uint64 {
	s.genMu.Lock()
	defer s.genMu.Unlock()
	next := s.entryGen[key] + 1
	s.entryGen[key] = next
	return next
}

func (s *Server) isCurrentEntryGen(key string, gen uint64) bool {
	if key == "" || gen == 0 {
		return true
	}
	s.genMu.Lock()
	defer s.genMu.Unlock()
	return s.entryGen[key] == gen
}

func (s *Server) lockBranch(repoID int64, baseRef string) func() {
	key := fmt.Sprintf("%d:%s", repoID, normalizeBaseRef(baseRef))
	s.branchMu.Lock()
	mu, ok := s.branchLocks[key]
	if !ok {
		mu = &sync.Mutex{}
		s.branchLocks[key] = mu
	}
	s.branchMu.Unlock()
	mu.Lock()
	return mu.Unlock
}

func (s *Server) processPullRequestExtendedJob(
	ctx context.Context,
	job prGateJob,
	extRunner ExtendedRunner,
	installToken, cloneURL string,
	publishFinal func(CheckRunRequest),
) {
	headSHA := job.headSHA
	baseSHA := job.baseSHA
	baseRef := job.baseRef
	prNum := job.pullNumber

	res, runErr := extRunner.RunExtended(ctx, RunRequest{
		Owner:        job.owner,
		Repo:         job.repoName,
		CloneURL:     cloneURL,
		InstallToken: installToken,
		BaseSHA:      baseSHA,
		HeadSHA:      headSHA,
		BaseRef:      baseRef,
		PullNumber:   prNum,
		Private:      !job.repository.IsPublic(),
		EventType:    "pull_request",
		EventKind:    IndexKindPullRequest,
	})
	if runErr != nil || res.AnalysisErr != nil {
		s.finalizeAndNotify(ctx, job, false, buildDegradedCheckRun(headSHA, "PR Gate evaluation failed to complete cleanly; failing closed"), nil, publishFinal)
		return
	}

	report := res.Report
	if s.indexStore != nil {
		unlock := s.lockBranch(job.repository.ID, baseRef)
		var upsertErr error
		if res.PatchID != "" && !res.EmptyDiff {
			if matches, findErr := s.indexStore.FindByPatchID(ctx, job.repository.ID, baseRef, res.PatchID); findErr == nil {
				canonicalPR := 0
				otherPR := 0
				for _, m := range matches {
					if m.PRNumber <= 0 || m.PRNumber == prNum {
						continue
					}
					if otherPR == 0 || m.PRNumber < otherPR {
						otherPR = m.PRNumber
					}
					if m.PRNumber < prNum && (canonicalPR == 0 || m.PRNumber < canonicalPR) {
						canonicalPR = m.PRNumber
					}
				}
				if canonicalPR > 0 {
					report.Notices = append(report.Notices, prgate.NoticeItem{
						Code:    "duplicate_patch_id",
						Message: fmt.Sprintf("Advisory: identical canonical patch-id matches open PR #%d (canonical). No pull requests are closed automatically.", canonicalPR),
					})
					report.Summary.Notices = len(report.Notices)
				} else if otherPR > 0 {
					report.Notices = append(report.Notices, prgate.NoticeItem{
						Code:    "duplicate_patch_id",
						Message: fmt.Sprintf("Advisory: identical canonical patch-id matches open PR #%d (PR #%d is canonical). No pull requests are closed automatically.", otherPR, prNum),
					})
					report.Summary.Notices = len(report.Notices)
				}
			}
		}

		if prNum > 0 && s.isCurrentEntryGen(job.entryKey, job.entryGen) {
			upsertErr = s.indexStore.Upsert(ctx, PRIndexEntry{
				RepoID:          job.repository.ID,
				Kind:            IndexKindPullRequest,
				PRNumber:        prNum,
				BaseRef:         baseRef,
				BaseSHA:         baseSHA,
				HeadSHA:         headSHA,
				PatchID:         res.PatchID,
				ChangedFiles:    res.ChangedFiles,
				HashedSymbolIDs: res.HashedSymbolIDs,
				SymbolFiles:     res.SymbolFiles,
				UpdatedAt:       time.Now().UTC(),
			})
		}
		unlock()
		if upsertErr != nil {
			s.finalizeAndNotify(ctx, job, false, buildDegradedCheckRun(headSHA, "PR Gate index persistence failed; failing closed"), nil, publishFinal)
			return
		}
	}

	reportCopy := report
	s.finalizeAndNotify(ctx, job, false, s.buildReportCheckRun(ctx, headSHA, report), &reportCopy, publishFinal)
}

type symbolCollision struct {
	PeerPRNumber int
	PeerKind     string
	PeerHeadSHA  string
	OverlapCount int
	Files        []string
}

func (s *Server) processMergeGroupJob(
	ctx context.Context,
	job prGateJob,
	extRunner ExtendedRunner,
	installToken, cloneURL string,
	publishFinal func(CheckRunRequest),
) {
	headSHA := job.headSHA
	baseSHA := job.baseSHA
	baseRef := job.baseRef
	selfPRNum := extractMergeGroupPRNumber(job.headRef)

	// Serialize merge_group evaluations per (repo_id, base_ref) so concurrent
	// merge groups cannot read ListActive before a sibling upserts its entry.
	unlock := s.lockBranch(job.repository.ID, baseRef)
	defer unlock()

	var activePeers []PRIndexEntry
	var peerHeadSHAs []string
	if s.indexStore != nil {
		entries, listErr := s.indexStore.ListActive(ctx, job.repository.ID, baseRef)
		if listErr != nil {
			publishFinal(buildDegradedCheckRun(headSHA, "Merge queue index lookup failed; failing closed"))
			return
		}
		for _, e := range entries {
			if e.HeadSHA == headSHA {
				continue
			}
			if selfPRNum > 0 && e.Kind == IndexKindPullRequest && e.PRNumber == selfPRNum {
				continue
			}
			activePeers = append(activePeers, e)
			if gitrev.IsSHA40(e.HeadSHA) {
				peerHeadSHAs = append(peerHeadSHAs, e.HeadSHA)
			}
		}
	}

	res, runErr := extRunner.RunExtended(ctx, RunRequest{
		Owner:        job.owner,
		Repo:         job.repoName,
		CloneURL:     cloneURL,
		InstallToken: installToken,
		BaseSHA:      baseSHA,
		HeadSHA:      headSHA,
		BaseRef:      baseRef,
		PullNumber:   selfPRNum,
		Private:      !job.repository.IsPublic(),
		EventType:    "merge_group",
		EventKind:    IndexKindMergeGroup,
		PeerHeadSHAs: peerHeadSHAs,
	})
	if runErr != nil || res.AnalysisErr != nil {
		publishFinal(buildDegradedCheckRun(headSHA, "Merge queue verification failed to complete cleanly; failing closed"))
		return
	}

	if s.indexStore != nil && s.isCurrentEntryGen(job.entryKey, job.entryGen) {
		if err := s.indexStore.Upsert(ctx, PRIndexEntry{
			RepoID:          job.repository.ID,
			Kind:            IndexKindMergeGroup,
			PRNumber:        selfPRNum,
			BaseRef:         baseRef,
			BaseSHA:         baseSHA,
			HeadSHA:         headSHA,
			PatchID:         res.PatchID,
			ChangedFiles:    res.ChangedFiles,
			HashedSymbolIDs: res.HashedSymbolIDs,
			SymbolFiles:     res.SymbolFiles,
			UpdatedAt:       time.Now().UTC(),
		}); err != nil {
			publishFinal(buildDegradedCheckRun(headSHA, "Merge queue index persistence failed; failing closed"))
			return
		}
	}

	symCollisions := findSymbolCollisions(res.HashedSymbolIDs, res.SymbolFiles, res.ChangedFiles, activePeers)
	checkReq := s.buildMergeGroupCheckRun(ctx, headSHA, res, activePeers, symCollisions)
	publishFinal(checkReq)
}

func findSymbolCollisions(
	currentHashes []string,
	currentSymbolFiles map[string]string,
	currentChangedFiles []string,
	peers []PRIndexEntry,
) []symbolCollision {
	if len(currentHashes) == 0 || len(peers) == 0 {
		return nil
	}
	curSet := make(map[string]struct{}, len(currentHashes))
	for _, h := range currentHashes {
		if h != "" {
			curSet[h] = struct{}{}
		}
	}
	if len(curSet) == 0 {
		return nil
	}

	var collisions []symbolCollision
	for _, peer := range peers {
		if len(peer.HashedSymbolIDs) == 0 {
			continue
		}
		overlap := 0
		fileSet := make(map[string]struct{})
		for _, ph := range peer.HashedSymbolIDs {
			if _, ok := curSet[ph]; !ok {
				continue
			}
			overlap++
			if p, ok := currentSymbolFiles[ph]; ok && gitrev.CheckRepoPath(p) == nil {
				fileSet[p] = struct{}{}
			}
			if p, ok := peer.SymbolFiles[ph]; ok && gitrev.CheckRepoPath(p) == nil {
				fileSet[p] = struct{}{}
			}
		}
		if overlap == 0 {
			continue
		}
		if len(fileSet) == 0 {
			curFiles := make(map[string]struct{}, len(currentChangedFiles))
			for _, f := range currentChangedFiles {
				if gitrev.CheckRepoPath(f) == nil {
					curFiles[f] = struct{}{}
				}
			}
			for _, f := range peer.ChangedFiles {
				if _, ok := curFiles[f]; ok {
					fileSet[f] = struct{}{}
				}
			}
			if len(fileSet) == 0 {
				for _, f := range peer.ChangedFiles {
					if gitrev.CheckRepoPath(f) == nil {
						fileSet[f] = struct{}{}
					}
				}
			}
		}
		files := make([]string, 0, len(fileSet))
		for f := range fileSet {
			files = append(files, f)
		}
		sort.Strings(files)
		collisions = append(collisions, symbolCollision{
			PeerPRNumber: peer.PRNumber,
			PeerKind:     peer.Kind,
			PeerHeadSHA:  peer.HeadSHA,
			OverlapCount: overlap,
			Files:        files,
		})
	}
	sort.Slice(collisions, func(i, j int) bool {
		if collisions[i].PeerPRNumber != collisions[j].PeerPRNumber {
			return collisions[i].PeerPRNumber < collisions[j].PeerPRNumber
		}
		return collisions[i].PeerHeadSHA < collisions[j].PeerHeadSHA
	})
	return collisions
}

func (s *Server) buildMergeGroupCheckRun(
	ctx context.Context,
	headSHA string,
	res RunResult,
	peers []PRIndexEntry,
	symCollisions []symbolCollision,
) CheckRunRequest {
	checkReq := s.buildReportCheckRun(ctx, headSHA, res.Report)
	if len(res.MergeConflicts) == 0 && len(symCollisions) == 0 {
		return checkReq
	}

	peerPRByHead := make(map[string]int, len(peers))
	for _, p := range peers {
		if p.HeadSHA != "" && p.PRNumber > 0 {
			peerPRByHead[p.HeadSHA] = p.PRNumber
		}
	}

	var section strings.Builder
	section.WriteString("\n\n#### Merge Queue Collision Gate\n")

	if len(res.MergeConflicts) > 0 {
		section.WriteString("\n**Textual merge conflicts (`git merge-tree`):**\n")
		for _, c := range res.MergeConflicts {
			peerLabel := formatPeerLabel(peerPRByHead[c.PeerHeadSHA], c.PeerHeadSHA)
			if len(c.Files) == 0 {
				fmt.Fprintf(&section, "- Conflict with %s\n", peerLabel)
			} else {
				escaped := make([]string, 0, len(c.Files))
				for _, f := range c.Files {
					escaped = append(escaped, prgate.EscapeMarkdownPath(f))
				}
				fmt.Fprintf(&section, "- Conflict with %s on %s\n", peerLabel, strings.Join(escaped, ", "))
			}
		}
	}

	if len(symCollisions) > 0 {
		section.WriteString("\n**DevMap hashed symbol collisions:**\n")
		for _, c := range symCollisions {
			peerLabel := formatPeerLabel(c.PeerPRNumber, c.PeerHeadSHA)
			if len(c.Files) == 0 {
				fmt.Fprintf(&section, "- %d overlapping hashed symbol fingerprint(s) with %s\n", c.OverlapCount, peerLabel)
			} else {
				escaped := make([]string, 0, len(c.Files))
				for _, f := range c.Files {
					escaped = append(escaped, prgate.EscapeMarkdownPath(f))
				}
				fmt.Fprintf(&section, "- %d overlapping hashed symbol fingerprint(s) with %s in %s\n", c.OverlapCount, peerLabel, strings.Join(escaped, ", "))
			}
		}
	}

	// Fail closed on textual merge conflicts or semantic symbol collisions.
	checkReq.Conclusion = "failure"
	switch {
	case len(res.MergeConflicts) > 0 && len(symCollisions) > 0:
		checkReq.Output.Title = fmt.Sprintf("DevCouncil PR Gate: merge queue blocked (%d merge conflict(s), %d symbol collision(s))", len(res.MergeConflicts), len(symCollisions))
	case len(res.MergeConflicts) > 0:
		checkReq.Output.Title = fmt.Sprintf("DevCouncil PR Gate: merge queue blocked (%d textual merge conflict(s))", len(res.MergeConflicts))
	default:
		checkReq.Output.Title = fmt.Sprintf("DevCouncil PR Gate: merge queue blocked (%d DevMap symbol collision(s))", len(symCollisions))
	}

	combined := checkReq.Output.Summary + section.String()
	scrubbed, scrubErr := prgate.ScrubMarkdown(ctx, combined, s.cfg.Scrubber)
	if scrubErr != nil {
		checkReq.Conclusion = "failure"
		checkReq.Output.Title = "DevCouncil PR Gate: egress scrubbing failed (failing closed)"
		checkReq.Output.Summary = "Egress redaction failed while rendering the merge queue collision summary; failing closed."
		return checkReq
	}
	if len(scrubbed) > MaxCheckRunSummaryBytes {
		scrubbed = scrubbed[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}
	checkReq.Output.Summary = scrubbed

	// Add privacy-safe file annotations for conflicted/colliding paths.
	seenAnn := make(map[string]struct{})
	addAnn := func(path, title, msg string) {
		if len(checkReq.Output.Annotations) >= MaxCheckRunAnnotations {
			return
		}
		if path == "" || gitrev.CheckRepoPath(path) != nil {
			return
		}
		key := title + "\x00" + path
		if _, dup := seenAnn[key]; dup {
			return
		}
		seenAnn[key] = struct{}{}
		checkReq.Output.Annotations = append(checkReq.Output.Annotations, CheckRunAnnotation{
			Path:            path,
			StartLine:       1,
			EndLine:         1,
			AnnotationLevel: "failure",
			Title:           title,
			Message:         sanitizeAnnotationText(msg),
		})
	}
	for _, c := range res.MergeConflicts {
		peerLabel := formatPeerLabel(peerPRByHead[c.PeerHeadSHA], c.PeerHeadSHA)
		for _, f := range c.Files {
			addAnn(f, "devcouncil/merge-conflict", fmt.Sprintf("Textual merge conflict with %s", peerLabel))
		}
	}
	for _, c := range symCollisions {
		peerLabel := formatPeerLabel(c.PeerPRNumber, c.PeerHeadSHA)
		for _, f := range c.Files {
			addAnn(f, "devcouncil/symbol-collision", fmt.Sprintf("DevMap hashed symbol collision (%d fingerprint(s)) with %s", c.OverlapCount, peerLabel))
		}
	}

	return checkReq
}

func formatPeerLabel(prNumber int, headSHA string) string {
	if prNumber > 0 {
		return fmt.Sprintf("PR #%d", prNumber)
	}
	if len(headSHA) >= 12 {
		return fmt.Sprintf("merge queue commit `%s`", headSHA[:12])
	}
	return "active merge queue peer"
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
