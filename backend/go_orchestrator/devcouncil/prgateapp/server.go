package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"regexp"
	"strconv"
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
	Attestations       AttestationClient
	AttestationSecret  string
	Runner             Runner
	Scrubber           *redact.Scrubber
	Deliveries         *DeliveryCache
	RateLimiter        *KeyedRateLimiter
	WorkerCount        int
	QueueCapacity      int
	JobTimeout         time.Duration
	RateLimitPerMinute int
}

type prGateJob struct {
	deliveryID      string
	eventType       string // "pull_request" | "merge_group"
	event           PullRequestEvent
	mergeGroupEvent MergeGroupEvent
	owner           string
	repoName        string
}

type constituentPR struct {
	Number  int
	HeadSHA string
}

var mergeGroupPRNumberRe = regexp.MustCompile(`#([1-9][0-9]*)`)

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
	var installationID int64
	var repo RepositoryBody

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
		if !gitrev.IsSHA40(ev.PullRequest.Base.SHA) || !gitrev.IsSHA40(ev.PullRequest.Head.SHA) {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
			return
		}
		repo = ev.Repository
		installationID = ev.Installation.ID
		job = prGateJob{
			deliveryID: deliveryID,
			eventType:  "pull_request",
			event:      ev,
		}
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
		if !gitrev.IsSHA40(ev.MergeGroup.BaseSHA) || !gitrev.IsSHA40(ev.MergeGroup.HeadSHA) {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_commit_sha"})
			return
		}
		repo = ev.Repository
		installationID = ev.Installation.ID
		job = prGateJob{
			deliveryID:      deliveryID,
			eventType:       "merge_group",
			mergeGroupEvent: ev,
		}
	default:
		writeJSON(w, http.StatusOK, map[string]string{"status": "ignored_event"})
		return
	}

	owner, repoName, ok := splitOwnerRepo(repo.FullName)
	if !ok {
		owner = strings.TrimSpace(repo.Owner.Login)
		repoName = strings.TrimSpace(repo.Name)
	}
	if owner == "" || repoName == "" {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_repository"})
		return
	}
	if installationID <= 0 {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "missing_installation_id"})
		return
	}
	if s.cfg.GitHub == nil {
		writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "github_client_unconfigured"})
		return
	}
	job.owner = owner
	job.repoName = repoName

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

func (s *Server) processJob(job prGateJob) {
	ctx, cancel := context.WithTimeout(s.baseCtx, s.jobTimeout)
	defer cancel()

	var (
		installationID int64
		repo           RepositoryBody
		baseSHA        string
		headSHA        string
		baseRef        string
		prNum          int
	)
	if job.eventType == "merge_group" {
		mg := job.mergeGroupEvent
		installationID = mg.Installation.ID
		repo = mg.Repository
		baseSHA = mg.MergeGroup.BaseSHA
		headSHA = mg.MergeGroup.HeadSHA
		baseRef = normalizeBranchRef(mg.MergeGroup.BaseRef)
	} else {
		ev := job.event
		installationID = ev.Installation.ID
		repo = ev.Repository
		baseSHA = ev.PullRequest.Base.SHA
		headSHA = ev.PullRequest.Head.SHA
		baseRef = normalizeBranchRef(ev.PullRequest.Base.Ref)
		prNum = ev.PullRequest.Number
		if prNum == 0 {
			prNum = ev.Number
		}
	}

	installToken, err := s.cfg.GitHub.CreateInstallationToken(ctx, installationID, job.repoName)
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
		HeadSHA: headSHA,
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

	// Resolve subject pull requests for pre-CI dedup and Manvi attestation checks.
	var constituents []constituentPR
	if job.eventType == "merge_group" {
		constituents = s.resolveMergeGroupConstituents(ctx, installToken, job.owner, job.repoName, baseRef, job.mergeGroupEvent.MergeGroup)
	} else {
		constituents = []constituentPR{{Number: prNum, HeadSHA: headSHA}}
	}

	subjectPRNumbers := make([]int, 0, len(constituents))
	for _, c := range constituents {
		if c.Number > 0 {
			subjectPRNumbers = append(subjectPRNumbers, c.Number)
		}
	}

	// Pre-CI cross-PR file-overlap and patch-ID deduplication (`devcouncil/pr-dedup`).
	dedupCheck := s.runPreCIDedup(ctx, installToken, job.owner, job.repoName, headSHA, baseRef, subjectPRNumbers)
	_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, dedupCheck)

	// Manvi verification attestation enforcement (`devcouncil/verify`).
	verifyCheck := s.evaluateManviAttestations(ctx, fmt.Sprintf("%d", repo.ID), headSHA, job.eventType == "merge_group", constituents)
	_, _ = s.cfg.GitHub.CreateCheckRun(ctx, installToken, job.owner, job.repoName, verifyCheck)

	// Entitlement gate:
	//   - Public repositories ALWAYS run free and never consult the relay.
	//   - Private / internal repositories require server-side HMAC-authenticated
	//     entitlement from `gitpulse-relay` and fail closed on denial/error.
	if !repo.IsPublic() {
		if deniedCheck := s.checkPrivateEntitlement(ctx, installationID, repo, headSHA, job.owner, job.repoName); deniedCheck != nil {
			publishFinal(*deniedCheck)
			return
		}
	}

	// Dispatch pluggable PR Gate runner.
	var checkReq CheckRunRequest
	if s.cfg.Runner == nil {
		checkReq = buildDegradedCheckRun(headSHA, "DevCouncil PR Gate runner is not configured")
	} else {
		cloneURL := strings.TrimSpace(repo.CloneURL)
		if cloneURL == "" {
			cloneURL = fmt.Sprintf("https://github.com/%s/%s.git", job.owner, job.repoName)
		}
		report, runErr := s.cfg.Runner.Run(ctx, RunRequest{
			Owner:        job.owner,
			Repo:         job.repoName,
			CloneURL:     cloneURL,
			InstallToken: installToken,
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			PullNumber:   prNum,
			Private:      !repo.IsPublic(),
		})
		if runErr != nil {
			checkReq = buildDegradedCheckRun(headSHA, "PR Gate evaluation failed to complete cleanly; failing closed")
		} else {
			checkReq = s.buildReportCheckRun(ctx, headSHA, report)
		}
	}

	publishFinal(checkReq)
}

func (s *Server) resolveMergeGroupConstituents(
	ctx context.Context,
	token, owner, repo, baseRef string,
	mg MergeGroupBody,
) []constituentPR {
	seen := make(map[string]bool)
	var out []constituentPR
	add := func(num int, sha string) {
		sha = strings.ToLower(strings.TrimSpace(sha))
		if !gitrev.IsSHA40(sha) || seen[sha] {
			return
		}
		seen[sha] = true
		out = append(out, constituentPR{Number: num, HeadSHA: sha})
	}

	// 1. Direct pull_requests field in the merge_group payload if provided.
	for _, pr := range mg.PullRequests {
		add(pr.Number, pr.Head.SHA)
	}
	if len(out) > 0 {
		return out
	}

	// 2. Ask GitHub for pull requests associated with the merge group head commit.
	if prs, err := s.cfg.GitHub.ListCommitPullRequests(ctx, token, owner, repo, mg.HeadSHA); err == nil {
		for _, pr := range prs {
			add(pr.Number, pr.Head.SHA)
		}
	}
	if len(out) > 0 {
		return out
	}

	// 3. Parse PR numbers from merge_group.head_commit.message and match open PRs.
	if mg.HeadCommit != nil && strings.TrimSpace(mg.HeadCommit.Message) != "" {
		matches := mergeGroupPRNumberRe.FindAllStringSubmatch(mg.HeadCommit.Message, -1)
		if len(matches) > 0 {
			wanted := make(map[int]bool, len(matches))
			for _, m := range matches {
				if n, err := strconv.Atoi(m[1]); err == nil && n > 0 {
					wanted[n] = true
				}
			}
			if openPRs, err := s.cfg.GitHub.ListOpenPullRequests(ctx, token, owner, repo, baseRef); err == nil {
				for _, pr := range openPRs {
					if wanted[pr.Number] {
						add(pr.Number, pr.Head.SHA)
					}
				}
			}
		}
	}

	// 4. Fallback: check the merge group head SHA itself so we still fail closed.
	if len(out) == 0 {
		add(0, mg.HeadSHA)
	}
	return out
}

func (s *Server) evaluateManviAttestations(
	ctx context.Context,
	repoID, checkHeadSHA string,
	isMergeGroup bool,
	constituents []constituentPR,
) CheckRunRequest {
	if s.cfg.Attestations == nil {
		return CheckRunRequest{
			Name:       VerifyCheckRunName,
			HeadSHA:    checkHeadSHA,
			Status:     "completed",
			Conclusion: "failure",
			Output: CheckRunOutput{
				Title:   "DevCouncil Verify: attestation relay not configured (failing closed)",
				Summary: "Manvi verification attestation lookup via GitPulse Relay is not configured on this app instance; failing closed.\n\nTo satisfy `devcouncil/verify`, run task verification in Waylode and publish the signed attestation to GitPulse Relay.",
			},
		}
	}

	if len(constituents) == 0 {
		constituents = []constituentPR{{HeadSHA: checkHeadSHA}}
	}

	type itemResult struct {
		prNumber int
		sha      string
		passed   bool
		reason   string
		att      *VerifyAttestation
	}

	results := make([]itemResult, 0, len(constituents))
	allPassed := true
	anyMissing := false

	for _, c := range constituents {
		att, found, err := s.cfg.Attestations.LookupAttestation(ctx, repoID, c.HeadSHA)
		switch {
		case err != nil:
			allPassed = false
			results = append(results, itemResult{
				prNumber: c.Number,
				sha:      c.HeadSHA,
				passed:   false,
				reason:   "relay lookup failed: " + sanitizeAnnotationText(err.Error()),
			})
		case !found || att == nil:
			allPassed = false
			anyMissing = true
			results = append(results, itemResult{
				prNumber: c.Number,
				sha:      c.HeadSHA,
				passed:   false,
				reason:   "no Manvi verification attestation found in GitPulse Relay for this commit",
			})
		case s.cfg.AttestationSecret != "" && !VerifyAttestationSignature(s.cfg.AttestationSecret, *att):
			allPassed = false
			results = append(results, itemResult{
				prNumber: c.Number,
				sha:      c.HeadSHA,
				passed:   false,
				reason:   "attestation signature mismatch (failing closed)",
			})
		case !att.IsSettledPassed(repoID, c.HeadSHA):
			allPassed = false
			reason := fmt.Sprintf("attestation not settled/passed (state=%q, outcome=%q, degraded=%d, criteria=%d/%d)",
				sanitizeCode(att.State), sanitizeCode(att.Outcome), att.DegradedCount, att.CriteriaMet, att.CriteriaTotal)
			if !strings.EqualFold(strings.TrimSpace(att.CommitSHA), strings.TrimSpace(c.HeadSHA)) {
				reason = "attestation commit SHA mismatch (failing closed)"
			} else if strings.TrimSpace(att.RepositoryID) != strings.TrimSpace(repoID) {
				reason = "attestation repository ID mismatch (failing closed)"
			}
			results = append(results, itemResult{
				prNumber: c.Number,
				sha:      c.HeadSHA,
				passed:   false,
				reason:   reason,
				att:      att,
			})
		default:
			results = append(results, itemResult{
				prNumber: c.Number,
				sha:      c.HeadSHA,
				passed:   true,
				reason:   fmt.Sprintf("settled passed (%d/%d criteria met)", att.CriteriaMet, att.CriteriaTotal),
				att:      att,
			})
		}
	}

	var summary strings.Builder
	if isMergeGroup {
		summary.WriteString("### Manvi Merge Group Verification\n\n")
	} else {
		summary.WriteString("### Manvi Task Verification\n\n")
	}
	for _, r := range results {
		shortSHA := r.sha
		if len(shortSHA) > 12 {
			shortSHA = shortSHA[:12]
		}
		label := fmt.Sprintf("Commit `%s`", shortSHA)
		if r.prNumber > 0 {
			label = fmt.Sprintf("PR #%d (`%s`)", r.prNumber, shortSHA)
		}
		statusWord := "FAILED"
		if r.passed {
			statusWord = "PASSED"
		}
		fmt.Fprintf(&summary, "- **%s** — %s: %s\n", statusWord, label, r.reason)
	}

	if allPassed {
		title := "DevCouncil Verify: Manvi attestation passed"
		if len(results) == 1 && results[0].att != nil {
			title = fmt.Sprintf("DevCouncil Verify: passed (%d of %d criteria met)", results[0].att.CriteriaMet, results[0].att.CriteriaTotal)
		} else if isMergeGroup {
			title = fmt.Sprintf("DevCouncil Verify: all %d merge group PR(s) verified", len(results))
		}
		return CheckRunRequest{
			Name:       VerifyCheckRunName,
			HeadSHA:    checkHeadSHA,
			Status:     "completed",
			Conclusion: "success",
			Output: CheckRunOutput{
				Title:   title,
				Summary: summary.String(),
			},
		}
	}

	if anyMissing {
		summary.WriteString("\n#### How to satisfy `devcouncil/verify`\n\n")
		summary.WriteString("Pull requests opened outside Waylode do not have a signed attestation in GitPulse Relay. ")
		summary.WriteString("Open the repository in Waylode, run Manvi task verification (`work.verify.task`) on the exact head commit with a clean worktree, and approve verification publication to GitPulse Relay.")
	}

	title := "DevCouncil Verify: Manvi attestation required (failing closed)"
	if !anyMissing {
		title = "DevCouncil Verify: Manvi attestation failed or degraded (failing closed)"
	}
	return CheckRunRequest{
		Name:       VerifyCheckRunName,
		HeadSHA:    checkHeadSHA,
		Status:     "completed",
		Conclusion: "failure", // NEVER neutral
		Output: CheckRunOutput{
			Title:   title,
			Summary: summary.String(),
		},
	}
}

func (s *Server) checkPrivateEntitlement(ctx context.Context, installationID int64, repo RepositoryBody, headSHA, owner, repoName string) *CheckRunRequest {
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
