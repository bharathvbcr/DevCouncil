package prgateapp

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

// IngressConfig configures the pure-Go webhook ingress service.
// Security boundary: IngressService holds ONLY WebhookSecret, JobStore, and
// KeyedRateLimiter — NEVER the GitHub App RSA private key, GitHub tokens, or
// Manvi/Bedrock credentials.
type IngressConfig struct {
	WebhookSecret      string
	Store              JobStore
	DeliveryTTL        time.Duration
	RateLimiter        *KeyedRateLimiter
	RateLimitPerMinute int
	// RequireGitHubReady is an optional readiness hook used by combined Server
	// mode to fail closed (503) when no GitHub client is configured.
	RequireGitHubReady func() bool
}

// IngressService verifies GitHub webhook HMAC signatures, deduplicates
// `X-GitHub-Delivery` durably across replicas, parses `pull_request` and
// `issue_comment` slash commands, and enqueues coalesced jobs into JobStore.
type IngressService struct {
	cfg         IngressConfig
	deliveryTTL time.Duration
	limiter     *KeyedRateLimiter
}

// NewIngressService constructs a webhook IngressService backed by a durable JobStore.
func NewIngressService(cfg IngressConfig) *IngressService {
	ttl := cfg.DeliveryTTL
	if ttl <= 0 {
		ttl = DefaultDeliveryTTL
	}
	limiter := cfg.RateLimiter
	if limiter == nil {
		rpm := cfg.RateLimitPerMinute
		if rpm <= 0 {
			rpm = DefaultRateLimitPerMinute
		}
		limiter = NewKeyedRateLimiter(rpm, rpm)
	}
	return &IngressService{
		cfg:         cfg,
		deliveryTTL: ttl,
		limiter:     limiter,
	}
}

// Handler returns the HTTP handler exposing `GET /healthz` and
// `POST /webhooks/github`.
func (s *IngressService) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", s.handleHealthz)
	mux.HandleFunc("/webhooks/github", s.handleGitHubWebhook)
	return mux
}

// EnqueueBatchSweep enqueues a non-urgent or scheduled review job onto the
// asynchronous Bedrock batch lane (`LaneBatch`) without blocking flex workers.
func (s *IngressService) EnqueueBatchSweep(ctx context.Context, job ReviewJob) (EnqueueResult, error) {
	if s.cfg.Store == nil {
		return EnqueueResult{}, ErrStoreUnavailable
	}
	job.Kind = JobKindBatchSweep
	job.Lane = LaneBatch
	if job.Priority <= 0 {
		job.Priority = PriorityBatch
	}
	return s.cfg.Store.EnqueueJob(ctx, job)
}

func (s *IngressService) handleHealthz(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet && r.Method != http.MethodHead {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	writeJSON(w, http.StatusOK, map[string]any{
		"ok":                 true,
		"role":               "ingress",
		"webhook_configured": s.cfg.WebhookSecret != "",
		"store_configured":   s.cfg.Store != nil,
	})
}

func (s *IngressService) handleGitHubWebhook(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
		return
	}
	// Fail closed when webhook secret or durable job store is unset.
	if s.cfg.WebhookSecret == "" {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "webhook_secret_unconfigured"})
		return
	}
	if s.cfg.Store == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "job_store_unconfigured"})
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

	var job ReviewJob
	switch eventType {
	case "pull_request":
		parsedJob, status, payload, ok := parsePullRequestWebhook(body, deliveryID)
		if !ok {
			writeJSON(w, status, payload)
			return
		}
		job = parsedJob
	case "merge_group":
		parsedJob, status, payload, ok := parseMergeGroupWebhook(body, deliveryID)
		if !ok {
			writeJSON(w, status, payload)
			return
		}
		job = parsedJob
	case "issue_comment":
		parsedJob, status, payload, ok := parseIssueCommentWebhook(body, deliveryID)
		if !ok {
			writeJSON(w, status, payload)
			return
		}
		job = parsedJob
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
		return
	}

	if s.cfg.RequireGitHubReady != nil && !s.cfg.RequireGitHubReady() {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "github_client_unconfigured"})
		return
	}

	// Durable replay check BEFORE consuming rate-limit budget or enqueueing.
	// Fail closed (503) if the durable store is unreachable.
	dup, err := s.cfg.Store.RecordDelivery(r.Context(), deliveryID, s.deliveryTTL)
	if err != nil {
		w.Header().Set("Retry-After", "30")
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "job_store_unavailable"})
		return
	}
	if dup {
		w.Header().Set("X-DevCouncil-Duplicate", "true")
		writeJSON(w, http.StatusOK, map[string]any{
			"status":      "duplicate_ignored",
			"duplicate":   true,
			"delivery_id": deliveryID,
		})
		return
	}

	// Per-installation + repository rate limiting. On rejection, clear
	// deliveryID so a later redelivery is not permanently dropped.
	rateKey := fmt.Sprintf("%d:%s/%s", job.InstallationID, job.Owner, job.Repo)
	if !s.limiter.Allow(rateKey) {
		_ = s.cfg.Store.RemoveDelivery(r.Context(), deliveryID)
		w.Header().Set("Retry-After", "60")
		writeJSON(w, http.StatusTooManyRequests, map[string]string{"error": "rate_limited"})
		return
	}

	enqRes, err := s.cfg.Store.EnqueueJob(r.Context(), job)
	if err != nil {
		_ = s.cfg.Store.RemoveDelivery(r.Context(), deliveryID)
		w.Header().Set("Retry-After", "30")
		if errors.Is(err, ErrQueueFull) {
			writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "worker_queue_full"})
			return
		}
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "job_store_unavailable"})
		return
	}

	resp := map[string]any{
		"status":      "accepted",
		"delivery_id": deliveryID,
		"job_id":      enqRes.Job.ID,
		"lane":        enqRes.Job.Lane,
	}
	if len(enqRes.SupersededIDs) > 0 {
		resp["superseded_job_ids"] = enqRes.SupersededIDs
	}
	writeJSON(w, http.StatusAccepted, resp)
}

func parsePullRequestWebhook(body []byte, deliveryID string) (ReviewJob, int, map[string]string, bool) {
	var ev PullRequestEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_json"}, false
	}
	switch ev.Action {
	case "opened", "synchronize", "reopened":
	default:
		return ReviewJob{}, http.StatusOK, map[string]string{"status": "ignored_action"}, false
	}

	owner, repoName, ok := splitOwnerRepo(ev.Repository.FullName)
	if !ok {
		owner = strings.TrimSpace(ev.Repository.Owner.Login)
		repoName = strings.TrimSpace(ev.Repository.Name)
	}
	if owner == "" || repoName == "" {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_repository"}, false
	}
	if ev.Installation.ID <= 0 {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"}, false
	}
	if !gitrev.IsSHA40(ev.PullRequest.Base.SHA) || !gitrev.IsSHA40(ev.PullRequest.Head.SHA) {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"}, false
	}
	prNum := ev.PullRequest.Number
	if prNum == 0 {
		prNum = ev.Number
	}
	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", owner, repoName)
	}

	return ReviewJob{
		DeliveryID:           deliveryID,
		Kind:                 JobKindPullRequest,
		Lane:                 LaneFlex,
		Priority:             PriorityPullRequest,
		InstallationID:       ev.Installation.ID,
		RepositoryID:         ev.Repository.ID,
		Owner:                owner,
		Repo:                 repoName,
		RepositoryFullName:   owner + "/" + repoName,
		RepositoryOwnerID:    ev.Repository.Owner.ID,
		RepositoryPrivate:    ev.Repository.Private,
		RepositoryVisibility: ev.Repository.NormalizedVisibility(),
		CloneURL:             cloneURL,
		PullNumber:           prNum,
		BaseRef:              normalizeBranchRef(ev.PullRequest.Base.Ref),
		BaseSHA:              ev.PullRequest.Base.SHA,
		HeadSHA:              ev.PullRequest.Head.SHA,
		HeadRef:              strings.TrimSpace(ev.PullRequest.Head.Ref),
		IsFork:               ev.PullRequest.IsFork(ev.Repository),
		CrossRepository:      ev.IsCrossRepository(),
	}, 0, nil, true
}

func parseMergeGroupWebhook(body []byte, deliveryID string) (ReviewJob, int, map[string]string, bool) {
	var ev MergeGroupEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_json"}, false
	}
	if ev.Action != "checks_requested" {
		return ReviewJob{}, http.StatusOK, map[string]string{"status": "ignored_action"}, false
	}

	owner, repoName, ok := splitOwnerRepo(ev.Repository.FullName)
	if !ok {
		owner = strings.TrimSpace(ev.Repository.Owner.Login)
		repoName = strings.TrimSpace(ev.Repository.Name)
	}
	if owner == "" || repoName == "" {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_repository"}, false
	}
	if ev.Installation.ID <= 0 {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"}, false
	}
	if !gitrev.IsSHA40(ev.MergeGroup.BaseSHA) || !gitrev.IsSHA40(ev.MergeGroup.HeadSHA) {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"}, false
	}
	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", owner, repoName)
	}

	return ReviewJob{
		DeliveryID:           deliveryID,
		Kind:                 JobKindMergeGroup,
		Lane:                 LaneFlex,
		Priority:             PriorityPullRequest,
		InstallationID:       ev.Installation.ID,
		RepositoryID:         ev.Repository.ID,
		Owner:                owner,
		Repo:                 repoName,
		RepositoryFullName:   owner + "/" + repoName,
		RepositoryOwnerID:    ev.Repository.Owner.ID,
		RepositoryPrivate:    ev.Repository.Private,
		RepositoryVisibility: ev.Repository.NormalizedVisibility(),
		CloneURL:             cloneURL,
		BaseRef:              normalizeBranchRef(ev.MergeGroup.BaseRef),
		BaseSHA:              ev.MergeGroup.BaseSHA,
		HeadSHA:              ev.MergeGroup.HeadSHA,
		HeadRef:              strings.TrimSpace(ev.MergeGroup.HeadRef),
	}, 0, nil, true
}

func parseIssueCommentWebhook(body []byte, deliveryID string) (ReviewJob, int, map[string]string, bool) {
	var ev IssueCommentEvent
	if err := json.Unmarshal(body, &ev); err != nil {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_json"}, false
	}
	if ev.Action != "created" {
		return ReviewJob{}, http.StatusOK, map[string]string{"status": "ignored_action"}, false
	}
	// Ignore comments on plain issues (only pull request comments are handled).
	if ev.Issue.PullRequest == nil {
		return ReviewJob{}, http.StatusOK, map[string]string{"status": "ignored_non_pr_comment"}, false
	}
	parsed, ok := ParseSlashCommand(ev.Comment.Body)
	if !ok {
		return ReviewJob{}, http.StatusOK, map[string]string{"status": "ignored_comment"}, false
	}

	owner, repoName, ok := splitOwnerRepo(ev.Repository.FullName)
	if !ok {
		owner = strings.TrimSpace(ev.Repository.Owner.Login)
		repoName = strings.TrimSpace(ev.Repository.Name)
	}
	if owner == "" || repoName == "" {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_repository"}, false
	}
	if ev.Installation.ID <= 0 {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"}, false
	}
	if ev.Issue.Number <= 0 {
		return ReviewJob{}, http.StatusBadRequest, map[string]string{"error": "invalid_pull_number"}, false
	}
	cloneURL := strings.TrimSpace(ev.Repository.CloneURL)
	if cloneURL == "" {
		cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", owner, repoName)
	}

	return ReviewJob{
		DeliveryID:           deliveryID,
		Kind:                 JobKindSlashCommand,
		Lane:                 LaneFlex,
		Priority:             PriorityInteractive,
		InstallationID:       ev.Installation.ID,
		RepositoryID:         ev.Repository.ID,
		Owner:                owner,
		Repo:                 repoName,
		RepositoryFullName:   owner + "/" + repoName,
		RepositoryOwnerID:    ev.Repository.Owner.ID,
		RepositoryPrivate:    ev.Repository.Private,
		RepositoryVisibility: ev.Repository.NormalizedVisibility(),
		CloneURL:             cloneURL,
		PullNumber:           ev.Issue.Number,
		Command:              parsed.Command,
		CommandArgs:          parsed.Args,
		CommentID:            ev.Comment.ID,
		CommentAuthor:        strings.TrimSpace(ev.Comment.User.Login),
	}, 0, nil, true
}
