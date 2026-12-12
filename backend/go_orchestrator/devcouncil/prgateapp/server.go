package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/modelrouter"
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

// ServerConfig configures the hosted DevCouncil PR Gate GitHub App server.
type ServerConfig struct {
	WebhookSecret      string
	GitHub             GitHubClient
	Entitlements       EntitlementChecker
	Runner             Runner
	ReviewEngine       *prreview.Orchestrator
	BotLogin           string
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
	jobKindSlashCommand
)

type prGateJob struct {
	kind            jobKind
	deliveryID      string
	event           PullRequestEvent
	owner           string
	repoName        string
	repository      RepositoryBody
	installationID  int64
	pullNumber      int
	baseSHA         string
	headSHA         string
	prTitle         string
	prBody          string
	command         SlashCommand
	commentID       int64
	isReviewComment bool
	focusPath       string
	focusLine       int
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

	var job prGateJob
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
		prNum := ev.PullRequest.Number
		if prNum == 0 {
			prNum = ev.Number
		}
		job = prGateJob{
			kind:           jobKindPullRequest,
			deliveryID:     deliveryID,
			event:          ev,
			owner:          owner,
			repoName:       repoName,
			repository:     ev.Repository,
			installationID: ev.Installation.ID,
			pullNumber:     prNum,
			baseSHA:        ev.PullRequest.Base.SHA,
			headSHA:        ev.PullRequest.Head.SHA,
			prTitle:        ev.PullRequest.Title,
			prBody:         ev.PullRequest.Body,
		}

	case "issue_comment":
		var ev IssueCommentEvent
		if err := json.Unmarshal(body, &ev); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
			return
		}
		if ev.Action != "created" {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
			return
		}
		if ev.Issue.PullRequest == nil {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_non_pr_issue"})
			return
		}
		if IsSelfBot(ev.Comment.User, s.cfg.BotLogin) || IsSelfBot(ev.Sender, s.cfg.BotLogin) {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_bot"})
			return
		}
		cmd, ok := ParseSlashCommand(ev.Comment.Body)
		if !ok {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_comment"})
			return
		}
		owner, repoName, splitOK := splitOwnerRepo(ev.Repository.FullName)
		if !splitOK {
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
		if ev.Issue.Number <= 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_pull_number"})
			return
		}
		job = prGateJob{
			kind:           jobKindSlashCommand,
			deliveryID:     deliveryID,
			owner:          owner,
			repoName:       repoName,
			repository:     ev.Repository,
			installationID: ev.Installation.ID,
			pullNumber:     ev.Issue.Number,
			prTitle:        ev.Issue.Title,
			prBody:         ev.Issue.Body,
			command:        cmd,
			commentID:      ev.Comment.ID,
		}

	case "pull_request_review_comment":
		var ev PullRequestReviewCommentEvent
		if err := json.Unmarshal(body, &ev); err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
			return
		}
		if ev.Action != "created" {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_action"})
			return
		}
		if IsSelfBot(ev.Comment.User, s.cfg.BotLogin) || IsSelfBot(ev.Sender, s.cfg.BotLogin) {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_bot"})
			return
		}
		cmd, ok := ParseSlashCommand(ev.Comment.Body)
		if !ok {
			writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_comment"})
			return
		}
		owner, repoName, splitOK := splitOwnerRepo(ev.Repository.FullName)
		if !splitOK {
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
		if ev.PullRequest.Number <= 0 {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_pull_number"})
			return
		}
		job = prGateJob{
			kind:            jobKindSlashCommand,
			deliveryID:      deliveryID,
			owner:           owner,
			repoName:        repoName,
			repository:      ev.Repository,
			installationID:  ev.Installation.ID,
			pullNumber:      ev.PullRequest.Number,
			baseSHA:         ev.PullRequest.Base.SHA,
			headSHA:         ev.PullRequest.Head.SHA,
			prTitle:         ev.PullRequest.Title,
			prBody:          ev.PullRequest.Body,
			command:         cmd,
			commentID:       ev.Comment.ID,
			isReviewComment: true,
			focusPath:       ev.Comment.Path,
			focusLine:       ev.Comment.Line,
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
	rateKey := fmt.Sprintf("%d:%s/%s", job.installationID, job.owner, job.repoName)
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

func (s *Server) processJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	if job.kind == jobKindSlashCommand {
		s.processSlashCommandJob(ctx, job)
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
	plan := "public"
	if !ev.Repository.IsPublic() {
		deniedCheck, entTier := s.checkPrivateEntitlement(ctx, ev.Installation.ID, ev.Repository, ev.PullRequest.Head.SHA, job.owner, job.repoName)
		if deniedCheck != nil {
			publishFinal(*deniedCheck)
			return
		}
		if entTier != "" {
			plan = entTier
		}
	}

	// Dispatch pluggable PR Gate runner (preserving isolated checkout and capturing
	// diff + DevMap blast context when Runner implements ContextRunner).
	var checkReq CheckRunRequest
	var bundle RunBundle
	var runErr error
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
		runReq := RunRequest{
			Owner:        job.owner,
			Repo:         job.repoName,
			CloneURL:     cloneURL,
			InstallToken: installToken,
			BaseSHA:      ev.PullRequest.Base.SHA,
			HeadSHA:      ev.PullRequest.Head.SHA,
			PullNumber:   prNum,
			Private:      !ev.Repository.IsPublic(),
		}
		if ctxRunner, ok := s.cfg.Runner.(ContextRunner); ok {
			bundle, runErr = ctxRunner.RunWithContext(ctx, runReq)
		} else {
			bundle.Report, runErr = s.cfg.Runner.Run(ctx, runReq)
		}
		if runErr != nil {
			checkReq = buildDegradedCheckRun(ev.PullRequest.Head.SHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		} else {
			checkReq = s.buildReportCheckRun(ctx, ev.PullRequest.Head.SHA, bundle.Report)
		}
	}

	publishFinal(checkReq)

	// When the embedded multi-persona review engine is configured, run parallel
	// personas over the sanitized diff + DevMap blast context and publish the
	// scrubbed sticky walkthrough + Pull Request Review with inline suggestions.
	if s.cfg.ReviewEngine != nil && runErr == nil && job.pullNumber > 0 {
		s.runAndPublishReview(ctx, installToken, job, prreview.ReviewContext{
			Owner:      job.owner,
			Repo:       job.repoName,
			PullNumber: job.pullNumber,
			BaseSHA:    ev.PullRequest.Base.SHA,
			HeadSHA:    ev.PullRequest.Head.SHA,
			Title:      ev.PullRequest.Title,
			Body:       ev.PullRequest.Body,
			Private:    !ev.Repository.IsPublic(),
			Plan:       plan,
			Trigger:    modelrouter.TriggerAutomatedPR,
			RawDiff:    bundle.Diff,
			Blast:      bundle.Blast,
		})
	}
}

func (s *Server) processSlashCommandJob(ctx context.Context, job prGateJob) {
	if s.cfg.ReviewEngine == nil {
		return
	}
	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, job.installationID, job.repoName)
	if err != nil {
		s.deliveries.Remove(job.deliveryID)
		return
	}

	baseSHA := job.baseSHA
	headSHA := job.headSHA
	prTitle := job.prTitle
	prBody := job.prBody
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		details, prErr := s.cfg.GitHub.GetPullRequest(ctx, installToken, job.owner, job.repoName, job.pullNumber)
		if prErr != nil || details == nil {
			s.deliveries.Remove(job.deliveryID)
			return
		}
		baseSHA = details.Base.SHA
		headSHA = details.Head.SHA
		if prTitle == "" {
			prTitle = details.Title
		}
		if prBody == "" {
			prBody = details.Body
		}
	}
	if !gitrev.IsSHA40(baseSHA) || !gitrev.IsSHA40(headSHA) {
		return
	}

	// Entitlement enforcement BEFORE invoking Bedrock: fail closed when unentitled.
	plan := "public"
	if !job.repository.IsPublic() {
		deniedCheck, entTier := s.checkPrivateEntitlement(ctx, job.installationID, job.repository, headSHA, job.owner, job.repoName)
		if deniedCheck != nil {
			return
		}
		if entTier != "" {
			plan = entTier
		}
	}

	var bundle RunBundle
	if ctxRunner, ok := s.cfg.Runner.(ContextRunner); ok {
		cloneURL := strings.TrimSpace(job.repository.CloneURL)
		if cloneURL == "" {
			cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
		}
		var runErr error
		bundle, runErr = ctxRunner.RunWithContext(ctx, RunRequest{
			Owner:        job.owner,
			Repo:         job.repoName,
			CloneURL:     cloneURL,
			InstallToken: installToken,
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			PullNumber:   job.pullNumber,
			Private:      !job.repository.IsPublic(),
		})
		if runErr != nil {
			return
		}
	}

	trigger := mapCommandTrigger(job.command.Kind)
	s.runAndPublishReview(ctx, installToken, job, prreview.ReviewContext{
		Owner:         job.owner,
		Repo:          job.repoName,
		PullNumber:    job.pullNumber,
		BaseSHA:       baseSHA,
		HeadSHA:       headSHA,
		Title:         prTitle,
		Body:          prBody,
		Private:       !job.repository.IsPublic(),
		Plan:          plan,
		Trigger:       trigger,
		CommandPrompt: job.command.Prompt,
		FocusPath:     job.focusPath,
		FocusLine:     job.focusLine,
		RawDiff:       bundle.Diff,
		Blast:         bundle.Blast,
	})
}

func (s *Server) runAndPublishReview(ctx context.Context, installToken string, job prGateJob, rc prreview.ReviewContext) {
	outcome, err := s.cfg.ReviewEngine.Review(ctx, rc)
	if err != nil {
		return
	}

	// CRITICAL INVARIANT: Pass ALL LLM-generated walkthroughs, replies, and
	// inline suggestions through redact.Scrubber and fail closed on any error.
	scrubbed, scrubErr := prreview.ScrubOutcome(ctx, outcome, s.cfg.Scrubber)
	if scrubErr != nil {
		return
	}

	if rc.Trigger == modelrouter.TriggerSlashAsk || rc.Trigger == modelrouter.TriggerSlashDescribe {
		replyBody := scrubbed.Reply
		if strings.TrimSpace(replyBody) == "" {
			replyBody = scrubbed.Walkthrough
		}
		if job.isReviewComment && job.commentID > 0 {
			_, _ = s.cfg.GitHub.CreateReviewCommentReply(ctx, installToken, job.owner, job.repoName, job.pullNumber, job.commentID, replyBody)
		} else {
			_, _ = s.cfg.GitHub.CreateIssueComment(ctx, installToken, job.owner, job.repoName, job.pullNumber, replyBody)
		}
		return
	}

	// Upsert sticky walkthrough summary comment (`<!-- devcouncil:pr-review -->`).
	if strings.TrimSpace(scrubbed.Walkthrough) != "" {
		s.upsertStickyReviewComment(ctx, installToken, job.owner, job.repoName, job.pullNumber, scrubbed.Walkthrough)
	}

	// Build inline Pull Request Review with suggestion blocks.
	reviewComments := make([]PullRequestReviewComment, 0, len(scrubbed.Suggestions))
	for _, sug := range scrubbed.Suggestions {
		rcItem := PullRequestReviewComment{
			Path: sug.Path,
			Line: sug.Line,
			Side: "RIGHT",
			Body: prreview.RenderSuggestionBody(sug),
		}
		if sug.StartLine > 0 && sug.StartLine < sug.Line {
			rcItem.StartLine = sug.StartLine
			rcItem.StartSide = "RIGHT"
		}
		reviewComments = append(reviewComments, rcItem)
	}

	reviewBody := fmt.Sprintf("DevCouncil multi-persona review completed (%d inline suggestion(s)).", len(reviewComments))
	_, _ = s.cfg.GitHub.CreatePullRequestReview(ctx, installToken, job.owner, job.repoName, job.pullNumber, PullRequestReviewRequest{
		CommitID: rc.HeadSHA,
		Body:     reviewBody,
		Event:    "COMMENT",
		Comments: reviewComments,
	})
}

func (s *Server) upsertStickyReviewComment(ctx context.Context, token, owner, repo string, pullNumber int, body string) {
	comments, err := s.cfg.GitHub.ListIssueComments(ctx, token, owner, repo, pullNumber)
	if err == nil {
		for _, c := range comments {
			if strings.HasPrefix(c.Body, prreview.StickyMarker) && IsSelfBot(c.User, s.cfg.BotLogin) {
				_, _ = s.cfg.GitHub.UpdateIssueComment(ctx, token, owner, repo, c.ID, body)
				return
			}
		}
	}
	_, _ = s.cfg.GitHub.CreateIssueComment(ctx, token, owner, repo, pullNumber, body)
}

func mapCommandTrigger(kind SlashCommandKind) modelrouter.TriggerKind {
	switch kind {
	case SlashCommandReview:
		return modelrouter.TriggerSlashReview
	case SlashCommandDescribe:
		return modelrouter.TriggerSlashDescribe
	case SlashCommandImprove:
		return modelrouter.TriggerSlashImprove
	case SlashCommandAsk:
		return modelrouter.TriggerSlashAsk
	default:
		return modelrouter.TriggerSlashReview
	}
}

func (s *Server) checkPrivateEntitlement(ctx context.Context, installationID int64, repo RepositoryBody, headSHA, owner, repoName string) (*CheckRunRequest, string) {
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
		return &req, ""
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
		return nil, res.Tier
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
	return &req, ""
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
