package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

const (
	// PublisherTokenPath mints strictly read-only (`contents: read`) clone tokens for workers.
	PublisherTokenPath = "/v1/internal/tokens/read-only"
	// PublisherPRInfoPath resolves PR metadata (base/head SHA, head ref, fork status).
	PublisherPRInfoPath = "/v1/internal/pr-info"
	// PublisherStartCheckPath posts an initial `in_progress` Check Run.
	PublisherStartCheckPath = "/v1/internal/check-runs/start"
	// PublisherPublishPath publishes final Check Runs, verified inline PR reviews,
	// sticky comments, and fork-safe `/autofix` commits.
	PublisherPublishPath = "/v1/internal/publish"
)

// ReadOnlyTokenBroker is the narrow credential interface exposed to
// ReviewWorkerPool. Review workers NEVER hold the GitHub App RSA private key
// and can ONLY request short-lived `contents: read` tokens and PR metadata.
type ReadOnlyTokenBroker interface {
	MintReadOnlyToken(ctx context.Context, installationID int64, repoName string) (string, error)
	ResolvePullRequest(ctx context.Context, installationID int64, owner, repo string, pullNumber int) (*PullRequestInfo, error)
}

// DiscoverSiblingsRequest specifies parameters for pre-CI sibling PR discovery.
type DiscoverSiblingsRequest struct {
	InstallationID int64  `json:"installation_id"`
	Owner          string `json:"owner"`
	Repo           string `json:"repo"`
	BaseRef        string `json:"base_ref,omitempty"`
	HeadSHA        string `json:"head_sha"`
	PullNumber     int    `json:"pull_number"`
}

// SiblingPRDiscoverer is an optional extension of ReadOnlyTokenBroker that
// lists bounded open sibling PRs on the same base branch for pre-CI dedup.
type SiblingPRDiscoverer interface {
	DiscoverSiblingPRs(ctx context.Context, req DiscoverSiblingsRequest) ([]SiblingPR, int, []string)
}

// ReviewPublisher is the isolated publishing interface invoked by
// ReviewWorkerPool after static and/or agentic analysis finishes.
type ReviewPublisher interface {
	StartCheckRun(ctx context.Context, req StartCheckRunRequest) (int64, error)
	PublishReview(ctx context.Context, req PublishRequest) (PublishResult, error)
}

// StartCheckRunRequest asks the publisher to create an initial `in_progress` Check Run.
type StartCheckRunRequest struct {
	InstallationID int64  `json:"installation_id"`
	Owner          string `json:"owner"`
	Repo           string `json:"repo"`
	HeadSHA        string `json:"head_sha"`
	Title          string `json:"title,omitempty"`
	Summary        string `json:"summary,omitempty"`
}

// PublishRequest hands static `pr-gate` outputs and/or an Ed25519-signed
// `manvi serve` (`work.review.pr`) review result to the isolated publisher.
type PublishRequest struct {
	InstallationID  int64            `json:"installation_id"`
	Owner           string           `json:"owner"`
	Repo            string           `json:"repo"`
	PullNumber      int              `json:"pull_number"`
	EventType       string           `json:"event_type,omitempty"`
	BaseSHA         string           `json:"base_sha,omitempty"`
	HeadSHA         string           `json:"head_sha"`
	HeadRef         string           `json:"head_ref,omitempty"`
	IsFork          bool             `json:"is_fork"`
	CrossRepository bool             `json:"cross_repository,omitempty"`
	CheckRunID      int64            `json:"check_run_id,omitempty"`
	StickyCommentID int64            `json:"sticky_comment_id,omitempty"`
	Command         SlashCommand     `json:"command,omitempty"`
	CheckRun        *CheckRunRequest `json:"check_run,omitempty"`
	StaticReport    *prgate.Report   `json:"static_report,omitempty"`
	VerifyReport    *VerifyReport    `json:"verify_report,omitempty"`
	VerifyCheckRun  *CheckRunRequest `json:"verify_check_run,omitempty"`
	DedupReport     *DedupReport     `json:"dedup_report,omitempty"`
	DedupCheckRun   *CheckRunRequest `json:"dedup_check_run,omitempty"`
	AgenticReview   *PRReviewResult  `json:"agentic_review,omitempty"`
	StickyMarkdown  string           `json:"sticky_markdown,omitempty"`
	CommitAutoFix   bool             `json:"commit_autofix,omitempty"`
}

// PublishResult reports the GitHub resource IDs created/updated by PublishReview.
type PublishResult struct {
	CheckRunID       int64  `json:"check_run_id,omitempty"`
	ReviewID         int64  `json:"review_id,omitempty"`
	StickyCommentID  int64  `json:"sticky_comment_id,omitempty"`
	AutoFixCommitSHA string `json:"autofix_commit_sha,omitempty"`
}

// PublisherConfig configures the isolated GitHub Publisher service.
// Only PublisherService holds the GitHub App RSA private key (inside GitHub).
type PublisherConfig struct {
	GitHub         GitHubClient
	Scrubber       *redact.Scrubber
	TrustedSigners dc.ReviewSigners
	Notifier       RelayNotifier
	// InternalAuthSecret authenticates worker -> publisher HTTP requests via
	// HMAC-SHA256 when running PublisherService as a standalone HTTP service.
	InternalAuthSecret string
	Now                func() time.Time
}

// PublisherService is the sole credentialed GitHub App publisher.
//
// Security invariants:
//   - Holds the GitHub App RSA private key; review workers never do.
//   - Verifies Ed25519 signatures on every `dc.ReviewRecord` against
//     TrustedSigners fail-closed before posting any agentic review or autofix.
//   - Runs `redact.Scrubber` on ALL egress text (Check Runs, inline comments,
//     sticky summaries, autofix commit messages) fail-closed.
//   - Never approves pull requests (`Event` is strictly `"COMMENT"`) and never
//     calls any GitHub merge endpoint.
//   - Mints on-demand `contents: write` strictly for verified, Ed25519-signed,
//     non-fork `/autofix` commits; refuses `contents: write` for fork PRs.
type PublisherService struct {
	cfg PublisherConfig
}

// NewPublisherService constructs an isolated PublisherService.
func NewPublisherService(cfg PublisherConfig) *PublisherService {
	return &PublisherService{cfg: cfg}
}

func (p *PublisherService) scrubber() *redact.Scrubber {
	if p.cfg.Scrubber != nil {
		return p.cfg.Scrubber
	}
	return &redact.Scrubber{}
}

func (p *PublisherService) mintToken(ctx context.Context, installationID int64, repoName string, scope TokenScope) (string, error) {
	if p.cfg.GitHub == nil {
		return "", errors.New("publisher github client is not configured")
	}
	if scoped, ok := p.cfg.GitHub.(ScopedGitHubClient); ok {
		return scoped.CreateScopedInstallationToken(ctx, installationID, repoName, scope)
	}
	if scope == TokenScopeAutoFix {
		return "", errors.New("github client does not support scoped on-demand autofix tokens")
	}
	return p.cfg.GitHub.CreateInstallationToken(ctx, installationID, repoName)
}

// MintReadOnlyToken implements ReadOnlyTokenBroker by minting a strictly
// `contents: read` installation token for review workers.
func (p *PublisherService) MintReadOnlyToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return p.mintToken(ctx, installationID, repoName, TokenScopeReadOnly)
}

// ResolvePullRequest implements ReadOnlyTokenBroker by fetching authoritative
// PR metadata using a read-only token.
func (p *PublisherService) ResolvePullRequest(ctx context.Context, installationID int64, owner, repo string, pullNumber int) (*PullRequestInfo, error) {
	scoped, ok := p.cfg.GitHub.(ScopedGitHubClient)
	if !ok {
		return nil, errors.New("github client does not support pull request lookup")
	}
	tok, err := p.mintToken(ctx, installationID, repo, TokenScopeReadOnly)
	if err != nil {
		return nil, err
	}
	return scoped.GetPullRequest(ctx, tok, owner, repo, pullNumber)
}

// DiscoverSiblingPRs lists bounded open sibling pull requests on the same base
// branch using a read-only checks/pull_requests:read installation token.
func (p *PublisherService) DiscoverSiblingPRs(ctx context.Context, req DiscoverSiblingsRequest) ([]SiblingPR, int, []string) {
	if p.cfg.GitHub == nil {
		return nil, 0, []string{"list_open_prs_failed"}
	}
	tok, err := p.mintToken(ctx, req.InstallationID, req.Repo, TokenScopeChecks)
	if err != nil {
		return nil, 0, []string{"list_open_prs_failed"}
	}
	openPRs, err := p.cfg.GitHub.ListOpenPullRequests(ctx, tok, req.Owner, req.Repo, req.BaseRef, MaxSiblingPRs)
	if err != nil {
		return nil, 0, []string{"list_open_prs_failed"}
	}

	var candidates []OpenPullRequest
	for _, pr := range openPRs {
		if req.PullNumber > 0 && pr.Number == req.PullNumber {
			continue
		}
		if pr.Head.SHA == "" || pr.Head.SHA == req.HeadSHA {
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

	sort.Slice(candidates, func(i, j int) bool {
		return candidates[i].Number < candidates[j].Number
	})

	if req.PullNumber <= 0 {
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

	targetFiles, err := p.cfg.GitHub.ListPullRequestFiles(ctx, tok, req.Owner, req.Repo, req.PullNumber, MaxPRFilesPerPR)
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
		sibFiles, fileErr := p.cfg.GitHub.ListPullRequestFiles(ctx, tok, req.Owner, req.Repo, pr.Number, MaxPRFilesPerPR)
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

// StartCheckRun creates the initial `in_progress` Check Run on GitHub.
func (p *PublisherService) StartCheckRun(ctx context.Context, req StartCheckRunRequest) (int64, error) {
	if p.cfg.GitHub == nil {
		return 0, errors.New("publisher github client is not configured")
	}
	tok, err := p.mintToken(ctx, req.InstallationID, req.Repo, TokenScopeChecks)
	if err != nil {
		return 0, err
	}
	title := strings.TrimSpace(req.Title)
	if title == "" {
		title = "DevCouncil PR Gate: running verification"
	}
	summary := strings.TrimSpace(req.Summary)
	if summary == "" {
		summary = "Static verification (secret scan, anti-stub rigor, DevMap blast qualification) is in progress."
	}
	resp, err := p.cfg.GitHub.CreateCheckRun(ctx, tok, req.Owner, req.Repo, CheckRunRequest{
		Name:    CheckRunName,
		HeadSHA: req.HeadSHA,
		Status:  "in_progress",
		Output: CheckRunOutput{
			Title:   title,
			Summary: summary,
		},
	})
	if err != nil {
		return 0, err
	}
	if resp == nil {
		return 0, nil
	}
	return resp.ID, nil
}

// PublishReview verifies signatures, scrubs all egress text fail-closed, and
// publishes Check Runs, inline Pull Request Review comments, sticky comments,
// and (when verified and non-fork) `/autofix` commits.
func (p *PublisherService) PublishReview(ctx context.Context, req PublishRequest) (PublishResult, error) {
	if p.cfg.GitHub == nil {
		return PublishResult{}, errors.New("publisher github client is not configured")
	}
	var out PublishResult
	scrubber := p.scrubber()

	// 1. Fail-closed Ed25519 signature verification for any agentic review BEFORE
	//    minting write tokens or publishing anything derived from it.
	if req.AgenticReview != nil {
		if err := req.AgenticReview.ReviewRecord.Validate(); err != nil {
			return PublishResult{}, fmt.Errorf("agentic review record validation failed (failing closed): %w", err)
		}
		if err := req.AgenticReview.ReviewRecord.VerifySignature(p.cfg.TrustedSigners); err != nil {
			return PublishResult{}, fmt.Errorf("agentic review Ed25519 signature verification failed (failing closed): %w", err)
		}
	}

	// 2. Build/scrub Check Runs if StaticReport/CheckRun/Verify/Dedup are provided.
	var checkReq *CheckRunRequest
	if req.StaticReport != nil {
		cr := buildReportCheckRunWithScrubber(ctx, req.HeadSHA, *req.StaticReport, p.cfg.Scrubber)
		checkReq = &cr
	} else if req.CheckRun != nil {
		cr := *req.CheckRun
		scrubbedSummary, err := scrubber.Scrub(ctx, cr.Output.Summary)
		if err != nil {
			return PublishResult{}, fmt.Errorf("egress scrub check run summary failed (failing closed): %w", err)
		}
		cr.Output.Summary = scrubbedSummary
		checkReq = &cr
	}

	// Structured auto-fix intent for failing pull_request Check Runs. Merge-group
	// runs have no pull request branch to fix, so they never emit an intent.
	var intent *AutoFixIntent
	if req.EventType == "pull_request" && checkReq != nil && checkReq.Conclusion == "failure" {
		nowFn := p.cfg.Now
		if nowFn == nil {
			nowFn = time.Now
		}
		built := BuildAutoFixIntent(prGateJob{
			eventType:       req.EventType,
			baseSHA:         req.BaseSHA,
			headSHA:         req.HeadSHA,
			pullNumber:      req.PullNumber,
			owner:           req.Owner,
			repoName:        req.Repo,
			headRef:         req.HeadRef,
			crossRepository: req.CrossRepository,
		}, *checkReq, req.StaticReport, nowFn())
		checkReq.Output.Summary = AppendAutoFixIntentSummary(checkReq.Output.Summary, built)
		intent = &built
	}

	var verifyReq *CheckRunRequest
	if req.VerifyReport != nil {
		cr := buildVerifyCheckRunWithScrubber(ctx, req.HeadSHA, *req.VerifyReport, p.cfg.Scrubber)
		verifyReq = &cr
	} else if req.VerifyCheckRun != nil {
		cr := *req.VerifyCheckRun
		verifyReq = &cr
	}

	var dedupReq *CheckRunRequest
	if req.DedupReport != nil {
		cr := buildDedupCheckRunWithScrubber(ctx, req.HeadSHA, *req.DedupReport, p.cfg.Scrubber)
		dedupReq = &cr
	} else if req.DedupCheckRun != nil {
		cr := *req.DedupCheckRun
		dedupReq = &cr
	}

	// Determine required token scope for Check Runs + Reviews/Comments.
	needsReviewScope := req.AgenticReview != nil || strings.TrimSpace(req.StickyMarkdown) != ""
	scope := TokenScopeChecks
	if needsReviewScope {
		scope = TokenScopeReview
	}

	var reviewTok string
	if checkReq != nil || verifyReq != nil || dedupReq != nil || needsReviewScope {
		var err error
		reviewTok, err = p.mintToken(ctx, req.InstallationID, req.Repo, scope)
		if err != nil {
			return PublishResult{}, err
		}
	}

	// 3. Publish Check Runs (`devcouncil/pr-gate`, `devcouncil/verify`, `devcouncil/pr-dedup`).
	if checkReq != nil {
		var resp *CheckRunResponse
		var err error
		if req.CheckRunID > 0 {
			resp, err = p.cfg.GitHub.UpdateCheckRun(ctx, reviewTok, req.Owner, req.Repo, req.CheckRunID, *checkReq)
		} else {
			resp, err = p.cfg.GitHub.CreateCheckRun(ctx, reviewTok, req.Owner, req.Repo, *checkReq)
		}
		if err != nil {
			return PublishResult{}, err
		}
		if resp != nil {
			out.CheckRunID = resp.ID
		}
	}
	if verifyReq != nil {
		if _, err := p.cfg.GitHub.CreateCheckRun(ctx, reviewTok, req.Owner, req.Repo, *verifyReq); err != nil {
			return out, err
		}
	}
	if dedupReq != nil {
		if _, err := p.cfg.GitHub.CreateCheckRun(ctx, reviewTok, req.Owner, req.Repo, *dedupReq); err != nil {
			return out, err
		}
	}
	if intent != nil && p.cfg.Notifier != nil {
		// Best-effort relay notification: never fail Check Run delivery if the
		// optional notification hook is unavailable.
		notifyCtx, notifyCancel := context.WithTimeout(ctx, 10*time.Second)
		_ = p.cfg.Notifier.NotifyAutoFixIntent(notifyCtx, *intent)
		notifyCancel()
	}

	// 4. Publish verified inline Pull Request Review comments (strictly COMMENT).
	scoped, hasScoped := p.cfg.GitHub.(ScopedGitHubClient)
	if req.AgenticReview != nil && hasScoped && req.PullNumber > 0 {
		scrubbedBody, err := scrubber.Scrub(ctx, req.AgenticReview.Summary)
		if err != nil {
			return out, fmt.Errorf("egress scrub review summary failed (failing closed): %w", err)
		}
		inlineComments := make([]PullRequestReviewComment, 0, len(req.AgenticReview.Comments))
		for _, c := range req.AgenticReview.Comments {
			if c.Path == "" || gitrev.CheckRepoPath(c.Path) != nil {
				continue
			}
			line := c.Line
			if line <= 0 {
				line = 1
			}
			side := strings.ToUpper(strings.TrimSpace(c.Side))
			if side != "LEFT" {
				side = "RIGHT"
			}
			scrubbedComment, err := scrubber.Scrub(ctx, c.Body)
			if err != nil {
				return out, fmt.Errorf("egress scrub inline comment failed (failing closed): %w", err)
			}
			inlineComments = append(inlineComments, PullRequestReviewComment{
				Path: c.Path,
				Line: line,
				Side: side,
				Body: scrubbedComment,
			})
		}
		revResp, err := scoped.CreatePullRequestReview(ctx, reviewTok, req.Owner, req.Repo, req.PullNumber, PullRequestReviewRequest{
			CommitID: req.HeadSHA,
			Body:     scrubbedBody,
			Event:    "COMMENT", // NEVER APPROVE
			Comments: inlineComments,
		})
		if err != nil {
			return out, err
		}
		if revResp != nil {
			out.ReviewID = revResp.ID
		}
	}

	// 5. Publish/update sticky summary comment (preserving StickyMarker).
	if strings.TrimSpace(req.StickyMarkdown) != "" && hasScoped && req.PullNumber > 0 {
		scrubbedSticky, err := scrubber.Scrub(ctx, req.StickyMarkdown)
		if err != nil {
			return out, fmt.Errorf("egress scrub sticky comment failed (failing closed): %w", err)
		}
		if !strings.Contains(scrubbedSticky, prgate.StickyMarker) {
			scrubbedSticky = prgate.StickyMarker + "\n" + scrubbedSticky
		}
		if len(scrubbedSticky) > prgate.MaxCommentBytes {
			scrubbedSticky = scrubbedSticky[:prgate.MaxCommentBytes] + "\n\n_(truncated)_"
		}
		var commentResp *IssueCommentResponse
		if req.StickyCommentID > 0 {
			commentResp, err = scoped.UpdateIssueComment(ctx, reviewTok, req.Owner, req.Repo, req.StickyCommentID, scrubbedSticky)
		} else {
			commentResp, err = scoped.CreateIssueComment(ctx, reviewTok, req.Owner, req.Repo, req.PullNumber, scrubbedSticky)
		}
		if err != nil {
			return out, err
		}
		if commentResp != nil {
			out.StickyCommentID = commentResp.ID
		}
	}

	// 6. On-demand `contents: write` strictly for verified, Ed25519-signed,
	//    non-fork `/autofix` commits.
	if req.CommitAutoFix && req.AgenticReview != nil && req.AgenticReview.AutoFix != nil {
		af := req.AgenticReview.AutoFix
		if req.IsFork {
			return out, errors.New("refusing autofix commit on fork pull request (contents:write prohibited on forks)")
		}
		if !af.Verified {
			return out, errors.New("refusing unverified autofix patch commit (failing closed)")
		}
		if !hasScoped {
			return out, errors.New("github client does not support autofix commits")
		}
		if strings.TrimSpace(req.HeadRef) == "" {
			return out, errors.New("autofix commit requires PR head branch ref")
		}
		if len(af.FileUpdates) == 0 {
			return out, errors.New("autofix commit requires verified file updates")
		}
		for _, f := range af.FileUpdates {
			if err := gitrev.CheckRepoPath(f.Path); err != nil {
				return out, fmt.Errorf("invalid autofix file path %q: %w", f.Path, err)
			}
		}
		scrubbedMsg, err := scrubber.Scrub(ctx, af.CommitMessage)
		if err != nil {
			return out, fmt.Errorf("egress scrub autofix commit message failed (failing closed): %w", err)
		}
		afTok, err := p.mintToken(ctx, req.InstallationID, req.Repo, TokenScopeAutoFix)
		if err != nil {
			return out, fmt.Errorf("mint on-demand autofix token: %w", err)
		}
		commitResp, err := scoped.CommitAutoFix(ctx, afTok, AutoFixCommitRequest{
			Owner:         req.Owner,
			Repo:          req.Repo,
			Branch:        req.HeadRef,
			ExpectedHead:  req.HeadSHA,
			CommitMessage: scrubbedMsg,
			Files:         af.FileUpdates,
			PatchDiff:     af.PatchDiff,
		})
		if err != nil {
			return out, err
		}
		if commitResp != nil {
			out.AutoFixCommitSHA = commitResp.CommitSHA
		}
	}

	return out, nil
}

// Handler returns the HMAC-authenticated HTTP handler for running
// PublisherService as an isolated Go service process.
func (p *PublisherService) Handler() http.Handler {
	mux := http.NewServeMux()
	mux.HandleFunc("/healthz", func(w http.ResponseWriter, r *http.Request) {
		writeJSON(w, http.StatusOK, map[string]any{
			"ok":                true,
			"role":              "publisher",
			"github_configured": p.cfg.GitHub != nil,
			"trusted_signers":   p.cfg.TrustedSigners.Count(),
		})
	})
	mux.HandleFunc(PublisherTokenPath, p.withInternalAuth(p.handleMintReadOnlyToken))
	mux.HandleFunc(PublisherPRInfoPath, p.withInternalAuth(p.handleResolvePR))
	mux.HandleFunc(PublisherStartCheckPath, p.withInternalAuth(p.handleStartCheck))
	mux.HandleFunc(PublisherPublishPath, p.withInternalAuth(p.handlePublish))
	return mux
}

func (p *PublisherService) withInternalAuth(next func(http.ResponseWriter, *http.Request, []byte)) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		if r.Method != http.MethodPost {
			writeJSON(w, http.StatusMethodNotAllowed, map[string]string{"error": "method_not_allowed"})
			return
		}
		if strings.TrimSpace(p.cfg.InternalAuthSecret) == "" {
			writeJSON(w, http.StatusServiceUnavailable, map[string]string{"error": "publisher_auth_unconfigured"})
			return
		}
		body, err := io.ReadAll(io.LimitReader(r.Body, 4<<20))
		if err != nil {
			writeJSON(w, http.StatusBadRequest, map[string]string{"error": "read_body_failed"})
			return
		}
		ts := strings.TrimSpace(r.Header.Get(HeaderAppTimestamp))
		sig := strings.TrimSpace(r.Header.Get(HeaderAppSignature))
		if !VerifyAppServiceSignature(strings.TrimSpace(p.cfg.InternalAuthSecret), r.Method, r.URL.Path, ts, body, sig) {
			writeJSON(w, http.StatusUnauthorized, map[string]string{"error": "invalid_service_signature"})
			return
		}
		next(w, r, body)
	}
}

func (p *PublisherService) handleMintReadOnlyToken(w http.ResponseWriter, r *http.Request, body []byte) {
	var req struct {
		InstallationID int64  `json:"installation_id"`
		Repo           string `json:"repo"`
	}
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	tok, err := p.MintReadOnlyToken(r.Context(), req.InstallationID, req.Repo)
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, map[string]string{"token": tok})
}

func (p *PublisherService) handleResolvePR(w http.ResponseWriter, r *http.Request, body []byte) {
	var req struct {
		InstallationID int64  `json:"installation_id"`
		Owner          string `json:"owner"`
		Repo           string `json:"repo"`
		PullNumber     int    `json:"pull_number"`
	}
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	info, err := p.ResolvePullRequest(r.Context(), req.InstallationID, req.Owner, req.Repo, req.PullNumber)
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, info)
}

func (p *PublisherService) handleStartCheck(w http.ResponseWriter, r *http.Request, body []byte) {
	var req StartCheckRunRequest
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	id, err := p.StartCheckRun(r.Context(), req)
	if err != nil {
		writeJSON(w, http.StatusBadGateway, map[string]string{"error": err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, map[string]int64{"check_run_id": id})
}

func (p *PublisherService) handlePublish(w http.ResponseWriter, r *http.Request, body []byte) {
	var req PublishRequest
	if err := json.Unmarshal(body, &req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid_json"})
		return
	}
	res, err := p.PublishReview(r.Context(), req)
	if err != nil {
		writeJSON(w, http.StatusUnprocessableEntity, map[string]string{"error": err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, res)
}

// HTTPPublisherClient calls an isolated remote PublisherService over HTTPS (or
// loopback HTTP in tests) using HMAC-SHA256 service authentication. Review
// workers using HTTPPublisherClient hold zero GitHub App private keys.
type HTTPPublisherClient struct {
	BaseURL      string
	ServiceToken string
	HTTPClient   *http.Client
	Now          func() time.Time
}

func (c *HTTPPublisherClient) post(ctx context.Context, path string, reqObj, respObj any) error {
	base := strings.TrimRight(strings.TrimSpace(c.BaseURL), "/")
	if base == "" {
		return errors.New("publisher URL is not configured")
	}
	if !strings.HasPrefix(base, "https://") && !isLoopbackHTTP(base) {
		return errors.New("publisher URL must use https://")
	}
	secret := strings.TrimSpace(c.ServiceToken)
	if secret == "" {
		return errors.New("publisher service auth secret is not configured")
	}
	payload, err := json.Marshal(reqObj)
	if err != nil {
		return err
	}
	httpReq, err := http.NewRequestWithContext(ctx, http.MethodPost, base+path, bytes.NewReader(payload))
	if err != nil {
		return err
	}
	nowFn := c.Now
	if nowFn == nil {
		nowFn = time.Now
	}
	ts := strconv.FormatInt(nowFn().Unix(), 10)
	sig := ComputeAppServiceSignature(secret, http.MethodPost, path, ts, payload)
	httpReq.Header.Set("Content-Type", "application/json")
	httpReq.Header.Set("Accept", "application/json")
	httpReq.Header.Set(HeaderAppTimestamp, ts)
	httpReq.Header.Set(HeaderAppSignature, sig)

	client := c.HTTPClient
	if client == nil {
		client = &http.Client{Timeout: 30 * time.Second}
	}
	resp, err := client.Do(httpReq)
	if err != nil {
		return err
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
	if err != nil {
		return err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("publisher %s failed (HTTP %d): %s", path, resp.StatusCode, strings.TrimSpace(string(body)))
	}
	if respObj != nil {
		if err := json.Unmarshal(body, respObj); err != nil {
			return fmt.Errorf("decode publisher response: %w", err)
		}
	}
	return nil
}

// MintReadOnlyToken implements ReadOnlyTokenBroker.
func (c *HTTPPublisherClient) MintReadOnlyToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	var resp struct {
		Token string `json:"token"`
	}
	if err := c.post(ctx, PublisherTokenPath, map[string]any{
		"installation_id": installationID,
		"repo":            repoName,
	}, &resp); err != nil {
		return "", err
	}
	if strings.TrimSpace(resp.Token) == "" {
		return "", errors.New("publisher returned empty read-only token")
	}
	return resp.Token, nil
}

// ResolvePullRequest implements ReadOnlyTokenBroker.
func (c *HTTPPublisherClient) ResolvePullRequest(ctx context.Context, installationID int64, owner, repo string, pullNumber int) (*PullRequestInfo, error) {
	var resp PullRequestInfo
	if err := c.post(ctx, PublisherPRInfoPath, map[string]any{
		"installation_id": installationID,
		"owner":           owner,
		"repo":            repo,
		"pull_number":     pullNumber,
	}, &resp); err != nil {
		return nil, err
	}
	return &resp, nil
}

// StartCheckRun implements ReviewPublisher.
func (c *HTTPPublisherClient) StartCheckRun(ctx context.Context, req StartCheckRunRequest) (int64, error) {
	var resp struct {
		CheckRunID int64 `json:"check_run_id"`
	}
	if err := c.post(ctx, PublisherStartCheckPath, req, &resp); err != nil {
		return 0, err
	}
	return resp.CheckRunID, nil
}

// PublishReview implements ReviewPublisher.
func (c *HTTPPublisherClient) PublishReview(ctx context.Context, req PublishRequest) (PublishResult, error) {
	var resp PublishResult
	if err := c.post(ctx, PublisherPublishPath, req, &resp); err != nil {
		return PublishResult{}, err
	}
	return resp, nil
}
