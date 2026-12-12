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
	VerifyRunner       VerifyRunner
	CollisionStore     CollisionStore
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
	MaxSiblingFanout   int
}

type prGateJob struct {
	deliveryID string
	eventType  string
	event      PullRequestEvent
	mergeGroup MergeGroupEvent
	owner      string
	repoName   string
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
		job            prGateJob
		installationID int64
		owner          string
		repoName       string
	)

	switch eventType {
	case "pull_request":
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
		var ok bool
		owner, repoName, ok = splitOwnerRepo(ev.Repository.FullName)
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
		if ev.Action != "closed" {
			if !gitrev.IsSHA40(ev.PullRequest.Base.SHA) || !gitrev.IsSHA40(ev.PullRequest.Head.SHA) {
				writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
				return
			}
		} else if ev.PullRequest.Number <= 0 && ev.Number <= 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_pull_number"})
			return
		}
		installationID = ev.Installation.ID
		job = prGateJob{
			deliveryID: deliveryID,
			eventType:  "pull_request",
			event:      ev,
			owner:      owner,
			repoName:   repoName,
		}

	case "merge_group":
		var mg MergeGroupEvent
		if err := json.Unmarshal(body, &mg); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
			return
		}
		if mg.Action != "checks_requested" {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
			return
		}
		var ok bool
		owner, repoName, ok = splitOwnerRepo(mg.Repository.FullName)
		if !ok {
			owner = strings.TrimSpace(mg.Repository.Owner.Login)
			repoName = strings.TrimSpace(mg.Repository.Name)
		}
		if owner == "" || repoName == "" {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
			return
		}
		if mg.Installation.ID <= 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
			return
		}
		if !gitrev.IsSHA40(mg.MergeGroup.BaseSHA) || !gitrev.IsSHA40(mg.MergeGroup.HeadSHA) {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
			return
		}
		installationID = mg.Installation.ID
		job = prGateJob{
			deliveryID: deliveryID,
			eventType:  "merge_group",
			mergeGroup: mg,
			owner:      owner,
			repoName:   repoName,
		}

	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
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
	rateKey := fmt.Sprintf("%d:%s/%s", installationID, owner, repoName)
	if !s.limiter.Allow(rateKey) {
		s.deliveries.Remove(deliveryID)
		w.Header().Set("Retry-After", "60")
		writeJSON(w, http.StatusTooManyRequests, map[string]string{"error": "rate_limited"})
		return
	}

	// Enqueue onto bounded worker pool and return 202 Accepted immediately (C1).
	if !s.enqueue(job) {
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

func (s *Server) maxSiblingFanout() int {
	if s.cfg.MaxSiblingFanout > 0 {
		return s.cfg.MaxSiblingFanout
	}
	return DefaultMaxSiblingFanout
}

func (s *Server) processJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	if job.eventType == "merge_group" {
		s.processMergeGroupJob(ctx, job)
		return
	}
	s.processPullRequestJob(ctx, job)
}

func (s *Server) processPullRequestJob(ctx context.Context, job prGateJob) {
	ev := job.event
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, ev.Installation.ID, job.repoName)
	if err != nil {
		// Transient GitHub auth failure: clear delivery ID so redelivery retries (C4).
		s.deliveries.Remove(job.deliveryID)
		return
	}

	if ev.Action == "closed" {
		s.processPullRequestClosed(ctx, installToken, job)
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
		if deniedCheck := s.checkPrivateEntitlement(ctx, ev.Repository, ev.Installation.ID, ev.PullRequest.Head.SHA, job.owner, job.repoName); deniedCheck != nil {
			publishFinal(*deniedCheck)
			return
		}
	}

	prNum := ev.PullRequest.Number
	if prNum == 0 {
		prNum = ev.Number
	}
	baseRef := NormalizeBaseRef(ev.PullRequest.Base.Ref)
	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}
	runReq := RunRequest{
		Owner:        job.owner,
		Repo:         job.repoName,
		CloneURL:     cloneURL,
		InstallToken: installToken,
		BaseRef:      baseRef,
		BaseSHA:      ev.PullRequest.Base.SHA,
		HeadSHA:      ev.PullRequest.Head.SHA,
		PullNumber:   prNum,
		Private:      !ev.Repository.IsPublic(),
	}

	// Dispatch pluggable PR Gate runner.
	var (
		checkReq   CheckRunRequest
		runOutcome RunOutcome
		hasOutcome bool
	)
	if s.cfg.Runner == nil {
		checkReq = buildDegradedCheckRun(ev.PullRequest.Head.SHA, "DevCouncil PR Gate runner is not configured")
	} else {
		var runErr error
		if detailed, ok := s.cfg.Runner.(DetailedRunner); ok {
			runOutcome, runErr = detailed.RunDetailed(ctx, runReq)
		} else {
			runOutcome.Report, runErr = s.cfg.Runner.Run(ctx, runReq)
		}
		if runErr != nil {
			checkReq = buildDegradedCheckRun(ev.PullRequest.Head.SHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		} else {
			hasOutcome = true
			checkReq = s.buildReportCheckRun(ctx, ev.PullRequest.Head.SHA, runOutcome.Report)
		}
	}

	publishFinal(checkReq)

	// Publish `devcouncil/verify` Check Run if Manvi verification ran or VerifyRunner is configured.
	if hasOutcome && runOutcome.Verify != nil {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, s.buildVerifyCheckRun(ctx, ev.PullRequest.Head.SHA, *runOutcome.Verify))
	} else if s.cfg.VerifyRunner != nil {
		vr, vErr := s.cfg.VerifyRunner.Verify(ctx, runReq)
		if vErr != nil {
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, buildDegradedVerifyCheckRun(ev.PullRequest.Head.SHA, "Manvi verification failed to complete cleanly; failing closed."))
		} else {
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, s.buildVerifyCheckRun(ctx, ev.PullRequest.Head.SHA, vr))
		}
	}

	// Update persistent PR collision index and publish `devcouncil/pr-dedup` on target + affected siblings.
	if s.cfg.CollisionStore != nil && ev.Repository.ID > 0 && prNum > 0 {
		s.indexAndPublishPRCollisions(ctx, installToken, job, prNum, baseRef, runOutcome, hasOutcome)
	}
}

func (s *Server) processPullRequestClosed(ctx context.Context, installToken string, job prGateJob) {
	if s.cfg.CollisionStore == nil {
		return
	}
	ev := job.event
	prNum := ev.PullRequest.Number
	if prNum == 0 {
		prNum = ev.Number
	}
	if prNum <= 0 || ev.Repository.ID <= 0 {
		return
	}
	baseRef := NormalizeBaseRef(ev.PullRequest.Base.Ref)
	tenant := TenantKey{
		InstallationID: ev.Installation.ID,
		RepositoryID:   ev.Repository.ID,
	}

	// Reconcile out-of-order deliveries against GitHub before mutating the index.
	if summary, err := s.cfg.GitHub.GetPullRequest(ctx, installToken, job.owner, job.repoName, prNum); err == nil && summary != nil {
		if strings.EqualFold(summary.State, "open") {
			return
		}
		if summary.BaseRef != "" {
			baseRef = NormalizeBaseRef(summary.BaseRef)
		}
	}

	peersBefore, err := s.cfg.CollisionStore.ListOpenPRs(ctx, tenant, baseRef)
	if err != nil {
		return
	}
	deleted, err := s.cfg.CollisionStore.DeletePR(ctx, tenant, baseRef, prNum)
	if err != nil || deleted == nil {
		return
	}

	// Find siblings that previously collided with the closed PR so their
	// `devcouncil/pr-dedup` Check Runs are re-evaluated and cleared.
	prevReport := DetectCollisions(*deleted, peersBefore)
	if !prevReport.HasCollisions() {
		return
	}
	peersAfter, err := s.cfg.CollisionStore.ListOpenPRs(ctx, tenant, baseRef)
	if err != nil {
		return
	}
	peerByNum := make(map[int]PRIndexRecord, len(peersAfter))
	for _, p := range peersAfter {
		peerByNum[p.PRNumber] = p
	}
	affected := make([]int, 0, len(prevReport.Collisions))
	for _, c := range prevReport.Collisions {
		if _, exists := peerByNum[c.PeerPRNumber]; exists {
			affected = append(affected, c.PeerPRNumber)
		}
	}
	sort.Ints(affected)
	fanoutLimit := s.maxSiblingFanout()
	if len(affected) > fanoutLimit {
		affected = affected[:fanoutLimit]
	}
	for _, siblingNum := range affected {
		sibling := peerByNum[siblingNum]
		sibReport := DetectCollisions(sibling, peersAfter)
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, BuildDedupCheckRun(sibling.HeadSHA, sibReport))
	}
}

func (s *Server) indexAndPublishPRCollisions(
	ctx context.Context,
	installToken string,
	job prGateJob,
	prNum int,
	baseRef string,
	outcome RunOutcome,
	hasOutcome bool,
) {
	ev := job.event
	tenant := TenantKey{
		InstallationID: ev.Installation.ID,
		RepositoryID:   ev.Repository.ID,
	}

	// Reconcile out-of-order webhook deliveries against GitHub's authoritative PR state.
	if summary, err := s.cfg.GitHub.GetPullRequest(ctx, installToken, job.owner, job.repoName, prNum); err == nil && summary != nil {
		if strings.EqualFold(summary.State, "closed") {
			_, _ = s.cfg.CollisionStore.DeletePR(ctx, tenant, baseRef, prNum)
			return
		}
		if summary.HeadSHA != "" && summary.HeadSHA != ev.PullRequest.Head.SHA {
			// Superseded commit delivery arrived out of order; do not overwrite newer state.
			return
		}
		if summary.BaseRef != "" {
			baseRef = NormalizeBaseRef(summary.BaseRef)
		}
	}

	// Never erase previously indexed collision evidence when the PR Gate run
	// failed or patch-ID extraction was degraded; fail closed instead.
	if !hasOutcome {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDegradedDedupCheckRun(ev.PullRequest.Head.SHA, "PR Gate evaluation did not complete cleanly; collision check failing closed."))
		return
	}
	if outcome.PatchIDDegraded {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDegradedDedupCheckRun(ev.PullRequest.Head.SHA, "Canonical patch-ID extraction did not complete cleanly; collision check failing closed."))
		return
	}

	peersBefore, listBeforeErr := s.cfg.CollisionStore.ListOpenPRs(ctx, tenant, baseRef)
	if listBeforeErr != nil {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDegradedDedupCheckRun(ev.PullRequest.Head.SHA, "Collision index read failed; failing closed."))
		return
	}

	var prevAffected []int
	for _, p := range peersBefore {
		if p.PRNumber == prNum {
			prevRep := DetectCollisions(p, peersBefore)
			for _, c := range prevRep.Collisions {
				prevAffected = append(prevAffected, c.PeerPRNumber)
			}
			break
		}
	}

	changedFiles := append([]string(nil), outcome.ChangedFiles...)
	if hasOutcome {
		changedFiles = append(changedFiles, outcome.Report.Blast.ChangedFiles...)
	}
	rec := PRIndexRecord{
		Tenant:            tenant,
		BaseRef:           baseRef,
		PRNumber:          prNum,
		BaseSHA:           ev.PullRequest.Base.SHA,
		HeadSHA:           ev.PullRequest.Head.SHA,
		PatchIDs:          outcome.PatchIDs,
		ChangedFiles:      changedFiles,
		SeedSymbolIDs:     outcome.Report.Blast.SeedSymbolIDs,
		ImpactedSymbolIDs: outcome.Report.Blast.ImpactedSymbolIDs,
		UpdatedAt:         time.Now().UTC(),
	}
	if err := s.cfg.CollisionStore.UpsertPR(ctx, rec); err != nil {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDegradedDedupCheckRun(ev.PullRequest.Head.SHA, "Collision index write failed; failing closed."))
		return
	}

	peersAfter, err := s.cfg.CollisionStore.ListOpenPRs(ctx, tenant, baseRef)
	if err != nil {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDegradedDedupCheckRun(ev.PullRequest.Head.SHA, "Collision index query failed; failing closed."))
		return
	}

	// Use the sanitized record stored in the index for collision detection.
	storedTarget := rec
	peerByNum := make(map[int]PRIndexRecord, len(peersAfter))
	for _, p := range peersAfter {
		peerByNum[p.PRNumber] = p
		if p.PRNumber == prNum {
			storedTarget = p
		}
	}

	targetReport := DetectCollisions(storedTarget, peersAfter)
	_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
		BuildDedupCheckRun(ev.PullRequest.Head.SHA, targetReport))

	affectedSet := make(map[int]struct{})
	for _, n := range prevAffected {
		if n != prNum {
			affectedSet[n] = struct{}{}
		}
	}
	for _, c := range targetReport.Collisions {
		if c.PeerPRNumber != prNum {
			affectedSet[c.PeerPRNumber] = struct{}{}
		}
	}
	affected := make([]int, 0, len(affectedSet))
	for n := range affectedSet {
		if _, ok := peerByNum[n]; ok {
			affected = append(affected, n)
		}
	}
	sort.Ints(affected)
	fanoutLimit := s.maxSiblingFanout()
	if len(affected) > fanoutLimit {
		affected = affected[:fanoutLimit]
	}
	for _, siblingNum := range affected {
		sibling := peerByNum[siblingNum]
		sibReport := DetectCollisions(sibling, peersAfter)
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDedupCheckRun(sibling.HeadSHA, sibReport))
	}
}

func (s *Server) processMergeGroupJob(ctx context.Context, job prGateJob) {
	mg := job.mergeGroup
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, mg.Installation.ID, job.repoName)
	if err != nil {
		s.deliveries.Remove(job.deliveryID)
		return
	}

	headSHA := mg.MergeGroup.HeadSHA
	baseRef := NormalizeBaseRef(mg.MergeGroup.BaseRef)

	// Entitlement gate for private repositories.
	if !mg.Repository.IsPublic() {
		if deniedCheck := s.checkPrivateEntitlement(ctx, mg.Repository, mg.Installation.ID, headSHA, job.owner, job.repoName); deniedCheck != nil {
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, *deniedCheck)
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, buildDegradedVerifyCheckRun(headSHA, "Private repository entitlement denied; failing closed."))
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, BuildDegradedDedupCheckRun(headSHA, "Private repository entitlement denied; failing closed."))
			return
		}
	}

	// 1. Check collision index for unresolved collisions on baseRef -> `devcouncil/pr-dedup`.
	if s.cfg.CollisionStore == nil {
		_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
			BuildDegradedDedupCheckRun(headSHA, "Collision index store is not configured; failing closed."))
	} else {
		tenant := TenantKey{
			InstallationID: mg.Installation.ID,
			RepositoryID:   mg.Repository.ID,
		}
		openPRs, listErr := s.cfg.CollisionStore.ListOpenPRs(ctx, tenant, baseRef)
		if listErr != nil {
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
				BuildDegradedDedupCheckRun(headSHA, "Collision index query failed for merge group; failing closed."))
		} else {
			pairs := DetectMergeGroupCollisions(openPRs)
			_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName,
				BuildMergeGroupDedupCheckRun(headSHA, baseRef, pairs))
		}
	}

	// 2. Run `devcouncil pr-gate` -> `devcouncil/pr-gate`.
	cloneURL := strings.TrimSpace(mg.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
	}
	runReq := RunRequest{
		Owner:        job.owner,
		Repo:         job.repoName,
		CloneURL:     cloneURL,
		InstallToken: installToken,
		BaseRef:      baseRef,
		BaseSHA:      mg.MergeGroup.BaseSHA,
		HeadSHA:      headSHA,
		Private:      !mg.Repository.IsPublic(),
		MergeGroup:   true,
	}

	var (
		gateCheck  CheckRunRequest
		runOutcome RunOutcome
		hasOutcome bool
	)
	if s.cfg.Runner == nil {
		gateCheck = buildDegradedCheckRun(headSHA, "DevCouncil PR Gate runner is not configured")
	} else {
		var runErr error
		if detailed, ok := s.cfg.Runner.(DetailedRunner); ok {
			runOutcome, runErr = detailed.RunDetailed(ctx, runReq)
		} else {
			runOutcome.Report, runErr = s.cfg.Runner.Run(ctx, runReq)
		}
		if runErr != nil {
			gateCheck = buildDegradedCheckRun(headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		} else {
			hasOutcome = true
			gateCheck = s.buildReportCheckRun(ctx, headSHA, runOutcome.Report)
		}
	}
	_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, gateCheck)

	// 3. Run Manvi verification -> `devcouncil/verify` (required on merge_group; fail-closed).
	var verifyCheck CheckRunRequest
	if hasOutcome && runOutcome.Verify != nil {
		verifyCheck = s.buildVerifyCheckRun(ctx, headSHA, *runOutcome.Verify)
	} else if s.cfg.VerifyRunner != nil {
		vr, vErr := s.cfg.VerifyRunner.Verify(ctx, runReq)
		if vErr != nil {
			verifyCheck = buildDegradedVerifyCheckRun(headSHA, "Manvi verification failed to complete cleanly; failing closed.")
		} else {
			verifyCheck = s.buildVerifyCheckRun(ctx, headSHA, vr)
		}
	} else {
		verifyCheck = buildDegradedVerifyCheckRun(headSHA, "Manvi verification runner is not configured; failing closed.")
	}
	_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, verifyCheck)
}

func (s *Server) buildVerifyCheckRun(ctx context.Context, headSHA string, report VerifyReport) CheckRunRequest {
	// CRITICAL INVARIANT: Degraded NEVER maps to `neutral` or `success`.
	conclusion := "failure"
	title := "DevCouncil Verify: verification failed"
	if report.Degraded {
		title = "DevCouncil Verify: verification degraded (failing closed)"
	} else if report.Passed {
		conclusion = "success"
		title = "DevCouncil Verify: passed"
	}
	summary := strings.TrimSpace(report.Summary)
	if summary == "" {
		if conclusion == "success" {
			summary = "Manvi verification passed."
		} else if report.Degraded {
			summary = "Manvi verification degraded; failing closed."
		} else {
			summary = "Manvi verification reported blocking findings."
		}
	}
	if s.cfg.Scrubber != nil {
		scrubbed, err := s.cfg.Scrubber.Scrub(ctx, summary)
		if err != nil {
			conclusion = "failure"
			title = "DevCouncil Verify: egress scrubbing failed (failing closed)"
			summary = "Egress redaction failed while rendering the verification summary; failing closed."
		} else {
			summary = scrubbed
		}
	}
	if code := sanitizeCode(report.ErrorCode); code != "" {
		summary += "\n\nError code: `" + code + "`"
	}
	if len(summary) > MaxCheckRunSummaryBytes {
		summary = summary[:MaxCheckRunSummaryBytes] + "\n\n_(truncated)_"
	}
	return CheckRunRequest{
		Name:       VerifyCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: conclusion,
		Output: CheckRunOutput{
			Title:   title,
			Summary: summary,
		},
	}
}

func buildDegradedVerifyCheckRun(headSHA, summary string) CheckRunRequest {
	return CheckRunRequest{
		Name:       VerifyCheckRunName,
		HeadSHA:    headSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   "DevCouncil Verify: verification degraded (failing closed)",
			Summary: summary,
		},
	}
}

func (s *Server) checkPrivateEntitlement(ctx context.Context, repo RepositoryBody, installationID int64, headSHA, owner, repoName string) *CheckRunRequest {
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
