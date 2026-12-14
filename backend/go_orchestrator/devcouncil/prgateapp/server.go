package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prdedup"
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
	// DefaultBackfillLimit bounds open PRs backfilled on cold start per repo.
	DefaultBackfillLimit = 25
)

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret      string
	GitHub             GitHubClient
	Entitlements       EntitlementChecker
	Runner             Runner
	MergeGroupRunner   MergeGroupRunner
	PRIndex            prdedup.IndexStore
	BackfillLimit      int
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
}

type jobKind int

const (
	jobKindPullRequest jobKind = iota
	jobKindMergeGroup
)

type prGateJob struct {
	kind       jobKind
	deliveryID string
	event      PullRequestEvent
	mgEvent    MergeGroupEvent
	owner      string
	repoName   string
}

// Server serves GitHub App webhooks and runs PR Gate analyses asynchronously on
// a bounded worker pool so webhook responses always beat GitHub's 10s timeout.
type Server struct {
	cfg           ServerConfig
	deliveries    *DeliveryCache
	limiter       *KeyedRateLimiter
	prIndex       prdedup.IndexStore
	backfillLimit int
	jobTimeout    time.Duration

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
	prIndex := cfg.PRIndex
	if prIndex == nil {
		prIndex = prdedup.NewPRIndex(prdedup.PRIndexConfig{})
	}
	backfillLimit := cfg.BackfillLimit
	if backfillLimit <= 0 {
		backfillLimit = DefaultBackfillLimit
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
		cfg:           cfg,
		deliveries:    deliveries,
		limiter:       limiter,
		prIndex:       prIndex,
		backfillLimit: backfillLimit,
		jobTimeout:    jobTimeout,
		jobs:          make(chan prGateJob, queueCap),
		baseCtx:       baseCtx,
		cancel:        cancel,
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
		_ = s.prIndex.Snapshot()
		return nil
	case <-ctx.Done():
		s.cancel()
		_ = s.prIndex.Snapshot()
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
		s.handlePullRequestWebhook(w, body, deliveryID)
		return
	case "merge_group":
		s.handleMergeGroupWebhook(w, body, deliveryID)
		return
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
		return
	}
}

func (s *Server) handlePullRequestWebhook(w http.ResponseWriter, body []byte, deliveryID string) {
	var ev PullRequestEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}

	owner, repoName, ok := splitOwnerRepo(ev.Repository.FullName)
	if !ok {
		owner = strings.TrimSpace(ev.Repository.Owner.Login)
		repoName = strings.TrimSpace(ev.Repository.Name)
	}

	switch ev.Action {
	case "opened", "synchronize", "reopened":
	case "closed":
		if owner == "" || repoName == "" {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
			return
		}
		prNum := ev.PullRequest.Number
		if prNum == 0 {
			prNum = ev.Number
		}
		if prNum <= 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_pull_number"})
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
		_ = s.prIndex.Remove(owner+"/"+repoName, prNum)
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "evicted",
			"delivery_id": deliveryID,
			"pr_number":   prNum,
		})
		return
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
		return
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
	if !s.enqueue(prGateJob{
		kind:       jobKindPullRequest,
		deliveryID: deliveryID,
		event:      ev,
		owner:      owner,
		repoName:   repoName,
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

func (s *Server) handleMergeGroupWebhook(w http.ResponseWriter, body []byte, deliveryID string) {
	var ev MergeGroupEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	if ev.Action != "checks_requested" {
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

	if !s.enqueue(prGateJob{
		kind:       jobKindMergeGroup,
		deliveryID: deliveryID,
		mgEvent:    ev,
		owner:      owner,
		repoName:   repoName,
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
	if job.kind == jobKindMergeGroup {
		s.processMergeGroupJob(job)
		return
	}
	s.processPullRequestJob(job)
}

func (s *Server) processPullRequestJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	ev := job.event
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, ev.Installation.ID, job.repoName)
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
		HeadSHA: ev.PullRequest.Head.SHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title:   "DevCouncil PR Gate: running verification",
			Summary: "Static verification (secret scan, anti-stub rigor, DevMap blast qualification) is in progress.",
		},
	}); initErr == nil && initialResp != nil {
		checkRunID = initialResp.ID
	}

	publishFinal := func(req CheckRunRequest) {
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

	// Entitlement gate:
	//   - Public repositories ALWAYS run free and never consult the relay.
	//   - Private / internal repositories require server-side HMAC-authenticated
	//     entitlement from `gitpulse-relay` and fail closed on denial/error.
	if !ev.Repository.IsPublic() {
		if deniedCheck := s.checkPrivateEntitlement(ctx, ev.PullRequest.Head.SHA, ev.Installation.ID, ev.Repository, job.owner, job.repoName, CheckRunName); deniedCheck != nil {
			publishFinal(*deniedCheck)
			return
		}
	}

	// Dispatch pluggable PR Gate runner.
	var checkReq CheckRunRequest
	if s.cfg.Runner == nil {
		checkReq = buildDegradedCheckRun(ev.PullRequest.Head.SHA, "DevCouncil PR Gate runner is not configured")
	} else {
		prNum := ev.PullRequest.Number
		if prNum == 0 {
			prNum = ev.Number
		}
		cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
		if cloneURL == "" {
			cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
		}
		repoKey := prdedup.NormalizeRepoKey(job.owner + "/" + job.repoName)
		if !s.prIndex.RepoInitialized(repoKey) {
			_ = s.backfillRepo(ctx, installToken, job.owner, job.repoName, cloneURL, prNum, !ev.Repository.IsPublic())
		}
		report, runErr := s.cfg.Runner.Run(ctx, RunRequest{
			Owner:        job.owner,
			Repo:         job.repoName,
			CloneURL:     cloneURL,
			InstallToken: installToken,
			BaseRef:      ev.PullRequest.Base.Ref,
			BaseSHA:      ev.PullRequest.Base.SHA,
			HeadSHA:      ev.PullRequest.Head.SHA,
			PullNumber:   prNum,
			Private:      !ev.Repository.IsPublic(),
		})
		if runErr != nil {
			checkReq = buildDegradedCheckRun(ev.PullRequest.Head.SHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		} else {
			entry := buildPREntry(repoKey, prNum, ev.PullRequest.Base.Ref, ev.PullRequest.Base.SHA, ev.PullRequest.Head.SHA, report)
			collisions := s.prIndex.LookupCollisions(repoKey, entry)
			if prNum > 0 {
				_ = s.prIndex.Upsert(entry)
			}
			checkReq = s.buildReportCheckRun(ctx, ev.PullRequest.Head.SHA, report)
			if len(collisions.DuplicateOfPRs) > 0 || len(collisions.SymbolOverlaps) > 0 {
				s.appendPRCollisionSection(ctx, &checkReq, collisions)
			}
		}
	}

	publishFinal(checkReq)
}

func (s *Server) processMergeGroupJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	ev := job.mgEvent
	headSHA := ev.MergeGroup.HeadSHA
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, ev.Installation.ID, job.repoName)
	if err != nil {
		s.deliveries.Remove(job.deliveryID)
		return
	}

	var checkRunID int64
	if initialResp, initErr := s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, CheckRunRequest{
		Name:    MergeQueueCheckRunName,
		HeadSHA: headSHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title:   "DevCouncil Merge Queue Gate: running checks",
			Summary: "Merge-tree conflict simulation and cross-PR DevMap symbol-overlap checks are in progress.",
		},
	}); initErr == nil && initialResp != nil {
		checkRunID = initialResp.ID
	}

	publishFinal := func(req CheckRunRequest) {
		var postErr error
		if checkRunID > 0 {
			_, postErr = s.cfg.GitHub.UpdateCheckRun(ctx, installToken, job.owner, job.repoName, checkRunID, req)
		} else {
			_, postErr = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, req)
		}
		if postErr != nil {
			s.deliveries.Remove(job.deliveryID)
		}
	}

	if !ev.Repository.IsPublic() {
		if deniedCheck := s.checkPrivateEntitlement(ctx, headSHA, ev.Installation.ID, ev.Repository, job.owner, job.repoName, MergeQueueCheckRunName); deniedCheck != nil {
			publishFinal(*deniedCheck)
			return
		}
	}

	mgRunner := s.resolveMergeGroupRunner()
	if mgRunner == nil {
		publishFinal(buildMergeQueueDegradedCheckRun(headSHA, "Merge queue runner is not configured; failing closed."))
		return
	}

	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}
	repoKey := prdedup.NormalizeRepoKey(job.owner + "/" + job.repoName)
	candidatePR := parseMergeGroupPRNumber(ev.MergeGroup.HeadRef)

	// Fail-closed invariant: if the repo index is uninitialized on cold start,
	// attempt bounded backfill; if backfill fails, conclude as failure.
	if !s.prIndex.RepoInitialized(repoKey) {
		if backfillErr := s.backfillRepo(ctx, installToken, job.owner, job.repoName, cloneURL, candidatePR, !ev.Repository.IsPublic()); backfillErr != nil || !s.prIndex.RepoInitialized(repoKey) {
			publishFinal(buildMergeQueueDegradedCheckRun(headSHA, "PR overlap index is uninitialized and cold-start backfill failed; failing closed."))
			return
		}
	}

	mgRes, runErr := mgRunner.RunMergeGroup(ctx, MergeGroupRunRequest{
		Owner:        job.owner,
		Repo:         job.repoName,
		CloneURL:     cloneURL,
		InstallToken: installToken,
		BaseRef:      ev.MergeGroup.BaseRef,
		BaseSHA:      ev.MergeGroup.BaseSHA,
		HeadRef:      ev.MergeGroup.HeadRef,
		HeadSHA:      headSHA,
		Private:      !ev.Repository.IsPublic(),
	})
	if runErr != nil {
		publishFinal(buildMergeQueueDegradedCheckRun(headSHA, "Merge-tree simulation or DevMap blast evaluation failed; failing closed."))
		return
	}

	candidate := buildPREntry(repoKey, candidatePR, ev.MergeGroup.BaseRef, ev.MergeGroup.BaseSHA, headSHA, mgRes.Report)
	collisions := s.prIndex.LookupCollisions(repoKey, candidate)

	publishFinal(s.buildMergeQueueCheckRun(ctx, headSHA, mgRes, collisions))
}

func (s *Server) resolveMergeGroupRunner() MergeGroupRunner {
	if s.cfg.MergeGroupRunner != nil {
		return s.cfg.MergeGroupRunner
	}
	if r, ok := s.cfg.Runner.(MergeGroupRunner); ok {
		return r
	}
	return nil
}

func (s *Server) backfillRepo(ctx context.Context, installToken, owner, repoName, cloneURL string, excludePR int, isPrivate bool) error {
	openPRs, err := s.cfg.GitHub.ListOpenPullRequests(ctx, installToken, owner, repoName, s.backfillLimit)
	if err != nil {
		return err
	}
	repoKey := prdedup.NormalizeRepoKey(owner + "/" + repoName)
	count := 0
	for _, pr := range openPRs {
		if count >= s.backfillLimit {
			break
		}
		if pr.Number <= 0 || pr.Number == excludePR {
			continue
		}
		entry := prdedup.PREntry{
			Repo:       repoKey,
			Number:     pr.Number,
			BaseBranch: pr.BaseRef,
			BaseSHA:    pr.BaseSHA,
			HeadSHA:    pr.HeadSHA,
		}
		if s.cfg.Runner != nil && gitrev.IsSHA40(pr.BaseSHA) && gitrev.IsSHA40(pr.HeadSHA) {
			if report, runErr := s.cfg.Runner.Run(ctx, RunRequest{
				Owner:        owner,
				Repo:         repoName,
				CloneURL:     cloneURL,
				InstallToken: installToken,
				BaseRef:      pr.BaseRef,
				BaseSHA:      pr.BaseSHA,
				HeadSHA:      pr.HeadSHA,
				PullNumber:   pr.Number,
				Private:      isPrivate,
			}); runErr == nil {
				entry = buildPREntry(repoKey, pr.Number, pr.BaseRef, pr.BaseSHA, pr.HeadSHA, report)
			}
		}
		_ = s.prIndex.Upsert(entry)
		count++
	}
	s.prIndex.MarkRepoInitialized(repoKey)
	return nil
}

func buildPREntry(repoKey string, prNum int, baseBranch, baseSHA, headSHA string, report prgate.Report) prdedup.PREntry {
	return prdedup.PREntry{
		Repo:               repoKey,
		Number:             prNum,
		BaseBranch:         baseBranch,
		BaseSHA:            baseSHA,
		HeadSHA:            headSHA,
		PatchID:            report.PatchID,
		EmptyDiff:          report.EmptyDiff,
		ChangedFiles:       report.Blast.ChangedFiles,
		SeedSymbolHashes:   prdedup.ScopeDigests(repoKey, report.Blast.SeedSymbolHashes),
		ImpactSymbolHashes: prdedup.ScopeDigests(repoKey, report.Blast.ImpactSymbolHashes),
	}
}

func parseMergeGroupPRNumber(headRef string) int {
	// GitHub merge queue refs use: refs/heads/gh-readonly-queue/<branch>/pr-<num>-<sha>
	idx := strings.Index(headRef, "/pr-")
	if idx < 0 {
		return 0
	}
	rest := headRef[idx+len("/pr-"):]
	end := 0
	for end < len(rest) && rest[end] >= '0' && rest[end] <= '9' {
		end++
	}
	if end == 0 {
		return 0
	}
	n, err := strconv.Atoi(rest[:end])
	if err != nil || n <= 0 {
		return 0
	}
	return n
}

func (s *Server) appendPRCollisionSection(ctx context.Context, checkReq *CheckRunRequest, collisions prdedup.IndexCheckResult) {
	section := renderCollisionMarkdown(collisions)
	if section == "" {
		return
	}
	scrubbed, err := s.cfg.Scrubber.Scrub(ctx, section)
	if err != nil {
		// Fail closed on egress scrubbing failure.
		checkReq.Conclusion = "failure"
		checkReq.Output.Title = "DevCouncil PR Gate: egress scrubbing failed (failing closed)"
		checkReq.Output.Summary = "Egress redaction failed while rendering cross-PR collision summary; failing closed."
		return
	}
	combined := checkReq.Output.Summary + "\n\n" + scrubbed
	if len(combined) > MaxCheckRunSummaryBytes {
		combined = combined[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}
	checkReq.Output.Summary = combined
	if checkReq.Conclusion == "success" {
		if len(collisions.DuplicateOfPRs) > 0 && len(collisions.SymbolOverlaps) > 0 {
			checkReq.Output.Title = fmt.Sprintf("DevCouncil PR Gate: passed (duplicate of #%d, %d semantic overlap(s))", collisions.CanonicalPR, len(collisions.SymbolOverlaps))
		} else if len(collisions.DuplicateOfPRs) > 0 {
			checkReq.Output.Title = fmt.Sprintf("DevCouncil PR Gate: passed (duplicate patch of #%d)", collisions.CanonicalPR)
		} else if len(collisions.SymbolOverlaps) > 0 {
			checkReq.Output.Title = fmt.Sprintf("DevCouncil PR Gate: passed (%d cross-PR symbol overlap(s))", len(collisions.SymbolOverlaps))
		}
	}
}

func (s *Server) buildMergeQueueCheckRun(ctx context.Context, headSHA string, mgRes MergeGroupRunResult, collisions prdedup.IndexCheckResult) CheckRunRequest {
	isDegraded := len(mgRes.Report.Degraded) > 0 ||
		mgRes.Report.Summary.Degraded > 0 ||
		len(mgRes.Report.Blast.Degraded) > 0 ||
		mgRes.Report.Blast.Error ||
		mgRes.Report.Outcome == prgate.OutcomeError

	hasConflict := mgRes.MergeTree.HasConflicts
	hasOverlap := len(collisions.SymbolOverlaps) > 0

	// Fail-closed invariant: degraded, merge-tree conflicts, or cross-PR
	// semantic symbol overlaps ALWAYS conclude as `failure`, NEVER `neutral`.
	conclusion := "success"
	title := "DevCouncil Merge Queue Gate: passed (clean merge-tree, no semantic overlaps)"
	switch {
	case isDegraded:
		conclusion = "failure"
		title = "DevCouncil Merge Queue Gate: degraded (failing closed)"
	case hasConflict && hasOverlap:
		conclusion = "failure"
		title = fmt.Sprintf("DevCouncil Merge Queue Gate: blocked (%d conflict file(s), %d semantic overlap(s))",
			len(mgRes.MergeTree.ConflictFiles), len(collisions.SymbolOverlaps))
	case hasConflict:
		conclusion = "failure"
		title = fmt.Sprintf("DevCouncil Merge Queue Gate: blocked (%d merge-tree conflict file(s))",
			len(mgRes.MergeTree.ConflictFiles))
	case hasOverlap:
		conclusion = "failure"
		title = fmt.Sprintf("DevCouncil Merge Queue Gate: blocked (%d cross-PR symbol overlap(s))",
			len(collisions.SymbolOverlaps))
	}

	var b strings.Builder
	b.WriteString("### DevCouncil Merge Queue Gate\n\n")
	fmt.Fprintf(&b, "- **Conclusion:** `%s` (`%s`)\n", conclusion, MergeQueueCheckRunName)
	fmt.Fprintf(&b, "- **Indexed peer PRs:** %d\n", collisions.IndexedPeers)
	if hasConflict {
		fmt.Fprintf(&b, "- **Merge-tree simulation:** conflicts in %d file(s)\n", len(mgRes.MergeTree.ConflictFiles))
		for _, p := range mgRes.MergeTree.ConflictFiles {
			fmt.Fprintf(&b, "  - %s\n", prgate.EscapeMarkdownPath(p))
		}
	} else {
		b.WriteString("- **Merge-tree simulation:** clean (no textual conflicts)\n")
	}
	if isDegraded {
		b.WriteString("- **DevMap blast qualification:** degraded (failing closed)\n")
	}
	if colMD := renderCollisionMarkdown(collisions); colMD != "" {
		b.WriteString("\n")
		b.WriteString(colMD)
	}

	summary := b.String()
	scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
	if err != nil {
		return buildMergeQueueDegradedCheckRun(headSHA, "Egress redaction failed while rendering merge-queue gate summary; failing closed.")
	}
	if len(scrubbed) > MaxCheckRunSummaryBytes {
		scrubbed = scrubbed[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}

	return CheckRunRequest{
		Name:       MergeQueueCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:   title,
			Summary: scrubbed,
		},
	}
}

func renderCollisionMarkdown(collisions prdedup.IndexCheckResult) string {
	if len(collisions.DuplicateOfPRs) == 0 && len(collisions.SymbolOverlaps) == 0 {
		return ""
	}
	var b strings.Builder
	b.WriteString("#### Cross-PR Deduplication & Semantic Overlap\n\n")
	if len(collisions.DuplicateOfPRs) > 0 {
		peers := make([]string, 0, len(collisions.DuplicateOfPRs))
		for _, n := range collisions.DuplicateOfPRs {
			peers = append(peers, fmt.Sprintf("#%d", n))
		}
		fmt.Fprintf(&b, "- **Exact patch-ID duplicate:** canonical PR `#%d` (matching PRs: %s)\n",
			collisions.CanonicalPR, strings.Join(peers, ", "))
	}
	if len(collisions.SymbolOverlaps) > 0 {
		b.WriteString("\n| Peer PR | Overlapping Symbols | Seed↔Seed | Seed↔Impact | Peer Changed Files |\n")
		b.WriteString("| --- | ---: | ---: | ---: | --- |\n")
		for _, ov := range collisions.SymbolOverlaps {
			var escapedFiles []string
			for _, p := range ov.PeerChangedFiles {
				escapedFiles = append(escapedFiles, prgate.EscapeMarkdownPath(p))
			}
			fileCell := "-"
			if len(escapedFiles) > 0 {
				fileCell = strings.Join(escapedFiles, ", ")
			}
			fmt.Fprintf(&b, "| #%d | %d | %d | %d | %s |\n",
				ov.PeerPR, ov.OverlapCount, ov.SeedToSeedCount,
				ov.SeedToImpactCount+ov.ImpactToSeedCount, fileCell)
		}
	}
	return b.String()
}

func buildMergeQueueDegradedCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       MergeQueueCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil Merge Queue Gate: verification degraded (failing closed)",
			Summary: summary,
		},
	}
}

func (s *Server) checkPrivateEntitlement(ctx context.Context, headSHA string, installationID int64, repo RepositoryBody, owner, repoName, checkRunName string) *CheckRunRequest {
	if s.cfg.Entitlements == nil {
		req := CheckRunRequest{
			Name:       checkRunName,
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
		InstallationID:       installationID,
		RepositoryID:         fmt.Sprintf("%d", repo.ID),
		RepositoryName:       owner + "/" + repoName,
		RepositoryOwnerID:    repo.Owner.ID,
		RepositoryVisibility: repo.NormalizedVisibility(),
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
		Name:       checkRunName,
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
