package prgateapp

import (
	"bytes"
	"context"
	"crypto"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"crypto/x509"
	"encoding/base64"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"strings"
	"time"
)

const (
	// DefaultGitHubAPIBase is the production GitHub REST API origin.
	DefaultGitHubAPIBase = "https://api.github.com"
	// CheckRunName is the GitHub Checks API check name posted by this App for PR Gate.
	CheckRunName = "devcouncil/pr-gate"
	// VerifyCheckRunName is the GitHub Checks API check name posted for Manvi verification.
	VerifyCheckRunName = "devcouncil/verify"
	// DedupCheckRunName is the GitHub Checks API check name posted for pre-CI PR dedup/collision checks.
	DedupCheckRunName = "devcouncil/pr-dedup"
	// MaxCheckRunAnnotations matches GitHub's per-request Checks API ceiling.
	MaxCheckRunAnnotations = 50
	// MaxCheckRunSummaryBytes stays safely below GitHub's 65,535-byte summary cap.
	MaxCheckRunSummaryBytes = 60_000
	// MaxGitHubListResponseBytes bounds REST list responses from GitHub.
	MaxGitHubListResponseBytes = 4 << 20
)

// CheckRunAnnotation is one GitHub Checks API file annotation.
type CheckRunAnnotation struct {
	Path            string `json:"path"`
	StartLine       int    `json:"start_line"`
	EndLine         int    `json:"end_line"`
	AnnotationLevel string `json:"annotation_level"` // notice | warning | failure
	Message         string `json:"message"`
	Title           string `json:"title,omitempty"`
}

// CheckRunOutput is the `output` object of a GitHub Check Run.
type CheckRunOutput struct {
	Title       string               `json:"title"`
	Summary     string               `json:"summary"`
	Annotations []CheckRunAnnotation `json:"annotations,omitempty"`
}

// CheckRunRequest is the payload sent to `POST /repos/{owner}/{repo}/check-runs`
// or `PATCH /repos/{owner}/{repo}/check-runs/{check_run_id}`.
type CheckRunRequest struct {
	Name       string         `json:"name"`
	HeadSHA    string         `json:"head_sha,omitempty"`
	Status     string         `json:"status"`               // queued | in_progress | completed
	Conclusion string         `json:"conclusion,omitempty"` // success | failure | action_required (NEVER neutral on degraded)
	Output     CheckRunOutput `json:"output"`
}

// CheckRunResponse holds the GitHub Check Run response fields we care about.
type CheckRunResponse struct {
	ID      int64  `json:"id"`
	HTMLURL string `json:"html_url,omitempty"`
}

// TokenScope enumerates least-privilege GitHub App installation token scopes.
// Review workers may only ever receive TokenScopeReadOnly (`contents: read`).
// Only the isolated publisher service may mint TokenScopeReview or
// TokenScopeAutoFix (strictly on-demand for verified non-fork `/autofix`).
type TokenScope string

const (
	// TokenScopeReadOnly grants strictly `contents: read` for ephemeral shallow checkouts.
	TokenScopeReadOnly TokenScope = "read_only"
	// TokenScopeChecks grants `contents: read`, `checks: write`, and `pull_requests: read`.
	TokenScopeChecks TokenScope = "checks"
	// TokenScopeReview grants `contents: read`, `checks: write`, and `pull_requests: write`
	// plus `issues: write` for posting inline PR reviews and sticky comments.
	TokenScopeReview TokenScope = "review"
	// TokenScopeAutoFix grants `contents: write` strictly on-demand for committing
	// a dcverify-verified, Ed25519-signed `/autofix` patch to a non-fork PR branch.
	TokenScopeAutoFix TokenScope = "autofix"
)

// PullRequestInfo carries authoritative PR metadata fetched from GitHub REST API.
type PullRequestInfo struct {
	Number  int    `json:"number"`
	State   string `json:"state"`
	Title   string `json:"title,omitempty"`
	BaseSHA string `json:"base_sha"`
	BaseRef string `json:"base_ref,omitempty"`
	HeadSHA string `json:"head_sha"`
	HeadRef string `json:"head_ref,omitempty"`
	IsFork  bool   `json:"is_fork"`
}

// PullRequestReviewComment is one inline comment in a GitHub Pull Request Review.
type PullRequestReviewComment struct {
	Path string `json:"path"`
	Line int    `json:"line"`
	Side string `json:"side,omitempty"` // RIGHT | LEFT
	Body string `json:"body"`
}

// PullRequestReviewRequest is the payload sent to
// `POST /repos/{owner}/{repo}/pulls/{pull_number}/reviews`.
// Event MUST be "COMMENT" (never "APPROVE" — autonomous PR merging/approval is
// strictly prohibited).
type PullRequestReviewRequest struct {
	CommitID string                     `json:"commit_id,omitempty"`
	Body     string                     `json:"body"`
	Event    string                     `json:"event"` // strictly "COMMENT"
	Comments []PullRequestReviewComment `json:"comments,omitempty"`
}

// PullRequestReviewResponse holds the GitHub Pull Request Review response.
type PullRequestReviewResponse struct {
	ID      int64  `json:"id"`
	HTMLURL string `json:"html_url,omitempty"`
}

// IssueCommentResponse holds the GitHub Issue/PR comment response.
type IssueCommentResponse struct {
	ID      int64  `json:"id"`
	HTMLURL string `json:"html_url,omitempty"`
}

// AutoFixFileUpdate represents one file update committed by a verified non-fork `/autofix`.
type AutoFixFileUpdate struct {
	Path    string `json:"path"`
	Content string `json:"content"`
}

// AutoFixCommitRequest describes a verified non-fork `/autofix` commit pushed to
// the PR head branch using an on-demand `contents: write` token.
type AutoFixCommitRequest struct {
	Owner         string              `json:"owner"`
	Repo          string              `json:"repo"`
	Branch        string              `json:"branch"`
	ExpectedHead  string              `json:"expected_head"`
	CommitMessage string              `json:"commit_message"`
	Files         []AutoFixFileUpdate `json:"files,omitempty"`
	PatchDiff     string              `json:"patch_diff,omitempty"`
}

// AutoFixCommitResponse returns the new commit SHA created on the PR head branch.
type AutoFixCommitResponse struct {
	CommitSHA string `json:"commit_sha"`
}

// OpenPullRequest is the subset of GitHub's `GET /repos/{owner}/{repo}/pulls`
// item needed for pre-CI sibling deduplication and collision checks.
type OpenPullRequest struct {
	Number int          `json:"number"`
	Title  string       `json:"title,omitempty"`
	State  string       `json:"state,omitempty"`
	Draft  bool         `json:"draft,omitempty"`
	Base   GitCommitRef `json:"base"`
	Head   GitCommitRef `json:"head"`
}

// PullRequestFile is the subset of GitHub's `GET /repos/{owner}/{repo}/pulls/{pull_number}/files`
// item needed to detect overlapping edited paths before fetching sibling commits.
type PullRequestFile struct {
	Filename string `json:"filename"`
	Status   string `json:"status,omitempty"`
}

// GitHubClient abstracts GitHub App token exchange, Pull Requests read APIs,
// and Checks API publishing so unit tests can inject a mock or `httptest` server.
type GitHubClient interface {
	CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error)
	CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error)
	UpdateCheckRun(ctx context.Context, token, owner, repo string, checkRunID int64, req CheckRunRequest) (*CheckRunResponse, error)
	ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, error)
	ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, error)
}

// ScopedGitHubClient extends GitHubClient with least-privilege scoped tokens,
// PR metadata resolution, Pull Request Review inline comments (`pull_requests: write`),
// sticky PR comments, and on-demand non-fork `/autofix` commits (`contents: write`).
// It intentionally exposes NO PR approval or merge endpoints.
type ScopedGitHubClient interface {
	GitHubClient
	CreateScopedInstallationToken(ctx context.Context, installationID int64, repoName string, scope TokenScope) (string, error)
	GetPullRequest(ctx context.Context, token, owner, repo string, pullNumber int) (*PullRequestInfo, error)
	CreatePullRequestReview(ctx context.Context, token, owner, repo string, pullNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error)
	CreateIssueComment(ctx context.Context, token, owner, repo string, issueNumber int, body string) (*IssueCommentResponse, error)
	UpdateIssueComment(ctx context.Context, token, owner, repo string, commentID int64, body string) (*IssueCommentResponse, error)
	CommitAutoFix(ctx context.Context, token string, req AutoFixCommitRequest) (*AutoFixCommitResponse, error)
}

// ParseRSAPrivateKeyPEM decodes a PKCS#1 (`RSA PRIVATE KEY`) or PKCS#8
// (`PRIVATE KEY`) PEM-encoded RSA private key.
func ParseRSAPrivateKeyPEM(pemBytes []byte) (*rsa.PrivateKey, error) {
	block, _ := pem.Decode(pemBytes)
	if block == nil {
		return nil, errors.New("no PEM block found in GitHub App private key")
	}
	if key, err := x509.ParsePKCS1PrivateKey(block.Bytes); err == nil {
		return key, nil
	}
	parsed, err := x509.ParsePKCS8PrivateKey(block.Bytes)
	if err != nil {
		return nil, fmt.Errorf("parse GitHub App RSA private key: %w", err)
	}
	rsaKey, ok := parsed.(*rsa.PrivateKey)
	if !ok {
		return nil, errors.New("GitHub App private key is not RSA")
	}
	return rsaKey, nil
}

// MintAppJWT constructs an RS256-signed GitHub App JWT valid for 9 minutes
// (issued 60s in the past to tolerate clock skew, within GitHub's 10m max).
func MintAppJWT(appID string, key *rsa.PrivateKey, now time.Time) (string, error) {
	appID = strings.TrimSpace(appID)
	if appID == "" {
		return "", errors.New("GitHub App ID is empty")
	}
	if key == nil {
		return "", errors.New("GitHub App private key is nil")
	}
	headerJSON, err := json.Marshal(map[string]string{
		"alg": "RS256",
		"typ": "JWT",
	})
	if err != nil {
		return "", err
	}
	claimsJSON, err := json.Marshal(map[string]any{
		"iat": now.Add(-60 * time.Second).Unix(),
		"exp": now.Add(9 * time.Minute).Unix(),
		"iss": appID,
	})
	if err != nil {
		return "", err
	}
	enc := base64.RawURLEncoding
	signingInput := enc.EncodeToString(headerJSON) + "." + enc.EncodeToString(claimsJSON)
	digest := sha256.Sum256([]byte(signingInput))
	sig, err := rsa.SignPKCS1v15(rand.Reader, key, crypto.SHA256, digest[:])
	if err != nil {
		return "", fmt.Errorf("sign GitHub App JWT: %w", err)
	}
	return signingInput + "." + enc.EncodeToString(sig), nil
}

// HTTPGitHubClient is the pure-stdlib GitHub App REST API client.
type HTTPGitHubClient struct {
	AppID      string
	PrivateKey *rsa.PrivateKey
	APIBase    string
	HTTPClient *http.Client
	Now        func() time.Time
}

func (c *HTTPGitHubClient) baseURL() string {
	base := strings.TrimRight(strings.TrimSpace(c.APIBase), "/")
	if base == "" {
		return DefaultGitHubAPIBase
	}
	return base
}

func (c *HTTPGitHubClient) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: 20 * time.Second}
}

func (c *HTTPGitHubClient) now() time.Time {
	if c.Now != nil {
		return c.Now()
	}
	return time.Now()
}

// CreateInstallationToken exchanges an RS256 App JWT for a repository-scoped
// installation access token (`contents: read`, `checks: write`, `pull_requests: read`).
func (c *HTTPGitHubClient) CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return c.CreateScopedInstallationToken(ctx, installationID, repoName, TokenScopeChecks)
}

// CreateScopedInstallationToken exchanges an RS256 App JWT for a least-privilege
// repository-scoped installation access token matching scope:
//   - TokenScopeReadOnly: contents: read
//   - TokenScopeChecks:   contents: read, checks: write
//   - TokenScopeReview:   contents: read, checks: write, pull_requests: write, issues: write
//   - TokenScopeAutoFix:  contents: write (on-demand for verified non-fork /autofix only)
func (c *HTTPGitHubClient) CreateScopedInstallationToken(ctx context.Context, installationID int64, repoName string, scope TokenScope) (string, error) {
	if installationID <= 0 {
		return "", fmt.Errorf("invalid GitHub installation ID: %d", installationID)
	}
	var perms map[string]string
	switch scope {
	case TokenScopeReadOnly:
		perms = map[string]string{
			"contents": "read",
		}
	case TokenScopeChecks:
		perms = map[string]string{
			"contents":      "read",
			"checks":        "write",
			"pull_requests": "read",
		}
	case TokenScopeReview:
		perms = map[string]string{
			"contents":      "read",
			"checks":        "write",
			"pull_requests": "write",
			"issues":        "write",
		}
	case TokenScopeAutoFix:
		perms = map[string]string{
			"contents": "write",
		}
	default:
		return "", fmt.Errorf("unsupported GitHub token scope %q", scope)
	}
	jwtToken, err := MintAppJWT(c.AppID, c.PrivateKey, c.now())
	if err != nil {
		return "", err
	}
	reqBody := map[string]any{
		"permissions": perms,
	}
	if strings.TrimSpace(repoName) != "" {
		reqBody["repositories"] = []string{strings.TrimSpace(repoName)}
	}
	payload, err := json.Marshal(reqBody)
	if err != nil {
		return "", err
	}
	endpoint := fmt.Sprintf("%s/app/installations/%d/access_tokens", c.baseURL(), installationID)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
	if err != nil {
		return "", err
	}
	req.Header.Set("Authorization", "Bearer "+jwtToken)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return "", fmt.Errorf("request installation token: %w", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return "", fmt.Errorf("read installation token response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return "", fmt.Errorf("github installation token failed (HTTP %d)", resp.StatusCode)
	}
	var parsed struct {
		Token string `json:"token"`
	}
	if err := json.Unmarshal(body, &parsed); err != nil {
		return "", fmt.Errorf("decode installation token response: %w", err)
	}
	if strings.TrimSpace(parsed.Token) == "" {
		return "", errors.New("github installation token response contained empty token")
	}
	return parsed.Token, nil
}

// CreateCheckRun publishes a Checks API check run on `owner/repo`.
func (c *HTTPGitHubClient) CreateCheckRun(ctx context.Context, token, owner, repo string, check CheckRunRequest) (*CheckRunResponse, error) {
	endpoint := fmt.Sprintf("%s/repos/%s/%s/check-runs", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo))
	return c.doCheckRunRequest(ctx, http.MethodPost, endpoint, token, owner, repo, check)
}

// UpdateCheckRun completes or updates an existing Checks API check run on `owner/repo`.
func (c *HTTPGitHubClient) UpdateCheckRun(ctx context.Context, token, owner, repo string, checkRunID int64, check CheckRunRequest) (*CheckRunResponse, error) {
	if checkRunID <= 0 {
		return nil, fmt.Errorf("invalid check_run_id: %d", checkRunID)
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/check-runs/%d", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), checkRunID)
	return c.doCheckRunRequest(ctx, http.MethodPatch, endpoint, token, owner, repo, check)
}

func (c *HTTPGitHubClient) doCheckRunRequest(ctx context.Context, method, endpoint, token, owner, repo string, check CheckRunRequest) (*CheckRunResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	payload, err := json.Marshal(check)
	if err != nil {
		return nil, err
	}
	req, err := http.NewRequestWithContext(ctx, method, endpoint, bytes.NewReader(payload))
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, fmt.Errorf("%s check run: %w", method, err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil, fmt.Errorf("read check run response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, fmt.Errorf("github %s check run failed (HTTP %d)", method, resp.StatusCode)
	}
	var out CheckRunResponse
	if err := json.Unmarshal(body, &out); err != nil {
		return nil, fmt.Errorf("decode check run response: %w", err)
	}
	return &out, nil
}

// GetPullRequest fetches authoritative pull request metadata (base SHA, head
// SHA, head ref, and fork status) from GitHub REST API.
func (c *HTTPGitHubClient) GetPullRequest(ctx context.Context, token, owner, repo string, pullNumber int) (*PullRequestInfo, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" || pullNumber <= 0 {
		return nil, errors.New("owner, repo, and positive pullNumber are required")
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), pullNumber)
	body, err := c.doGitHubJSON(ctx, http.MethodGet, endpoint, token, nil)
	if err != nil {
		return nil, fmt.Errorf("get pull request: %w", err)
	}
	var parsed struct {
		Number int    `json:"number"`
		State  string `json:"state"`
		Title  string `json:"title"`
		Base   struct {
			Ref  string         `json:"ref"`
			SHA  string         `json:"sha"`
			Repo RepositoryBody `json:"repo"`
		} `json:"base"`
		Head struct {
			Ref  string          `json:"ref"`
			SHA  string          `json:"sha"`
			Repo *RepositoryBody `json:"repo"`
		} `json:"head"`
	}
	if err := json.Unmarshal(body, &parsed); err != nil {
		return nil, fmt.Errorf("decode pull request response: %w", err)
	}
	prBody := PullRequestBody{
		Number: parsed.Number,
		State:  parsed.State,
		Title:  parsed.Title,
		Base:   GitCommitRef{Ref: parsed.Base.Ref, SHA: parsed.Base.SHA},
		Head:   GitCommitRef{Ref: parsed.Head.Ref, SHA: parsed.Head.SHA, Repo: parsed.Head.Repo},
	}
	return &PullRequestInfo{
		Number:  parsed.Number,
		State:   parsed.State,
		Title:   parsed.Title,
		BaseSHA: parsed.Base.SHA,
		BaseRef: parsed.Base.Ref,
		HeadSHA: parsed.Head.SHA,
		HeadRef: parsed.Head.Ref,
		IsFork:  prBody.IsFork(parsed.Base.Repo),
	}, nil
}

// CreatePullRequestReview posts an inline Pull Request Review using
// `pull_requests: write`.
//
// Guardrail: Event MUST be "COMMENT" (never "APPROVE" — autonomous PR approval
// and merging are strictly prohibited).
func (c *HTTPGitHubClient) CreatePullRequestReview(ctx context.Context, token, owner, repo string, pullNumber int, review PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" || pullNumber <= 0 {
		return nil, errors.New("owner, repo, and positive pullNumber are required")
	}
	event := strings.ToUpper(strings.TrimSpace(review.Event))
	if event == "" {
		event = "COMMENT"
	}
	if event != "COMMENT" {
		return nil, fmt.Errorf("refusing pull request review event %q: only COMMENT is permitted (autonomous PR approval is prohibited)", review.Event)
	}
	review.Event = "COMMENT"

	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d/reviews", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), pullNumber)
	body, err := c.doGitHubJSON(ctx, http.MethodPost, endpoint, token, review)
	if err != nil {
		return nil, fmt.Errorf("create pull request review: %w", err)
	}
	var out PullRequestReviewResponse
	if err := json.Unmarshal(body, &out); err != nil {
		return nil, fmt.Errorf("decode pull request review response: %w", err)
	}
	return &out, nil
}

// CreateIssueComment posts a new comment on a pull request or issue.
func (c *HTTPGitHubClient) CreateIssueComment(ctx context.Context, token, owner, repo string, issueNumber int, commentBody string) (*IssueCommentResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" || issueNumber <= 0 {
		return nil, errors.New("owner, repo, and positive issueNumber are required")
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/issues/%d/comments", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), issueNumber)
	body, err := c.doGitHubJSON(ctx, http.MethodPost, endpoint, token, map[string]string{"body": commentBody})
	if err != nil {
		return nil, fmt.Errorf("create issue comment: %w", err)
	}
	var out IssueCommentResponse
	if err := json.Unmarshal(body, &out); err != nil {
		return nil, fmt.Errorf("decode issue comment response: %w", err)
	}
	return &out, nil
}

// UpdateIssueComment updates an existing sticky comment on a pull request or issue.
func (c *HTTPGitHubClient) UpdateIssueComment(ctx context.Context, token, owner, repo string, commentID int64, commentBody string) (*IssueCommentResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" || commentID <= 0 {
		return nil, errors.New("owner, repo, and positive commentID are required")
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/issues/comments/%d", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), commentID)
	body, err := c.doGitHubJSON(ctx, http.MethodPatch, endpoint, token, map[string]string{"body": commentBody})
	if err != nil {
		return nil, fmt.Errorf("update issue comment: %w", err)
	}
	var out IssueCommentResponse
	if err := json.Unmarshal(body, &out); err != nil {
		return nil, fmt.Errorf("decode issue comment response: %w", err)
	}
	return &out, nil
}

// CommitAutoFix creates a commit on a non-fork PR head branch via GitHub's Git
// Data API (`trees` -> `commits` -> `refs/heads/{branch}`) using an on-demand
// `contents: write` token. Never force-pushes and never calls merge endpoints.
func (c *HTTPGitHubClient) CommitAutoFix(ctx context.Context, token string, req AutoFixCommitRequest) (*AutoFixCommitResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(req.Owner) == "" || strings.TrimSpace(req.Repo) == "" || strings.TrimSpace(req.Branch) == "" {
		return nil, errors.New("owner, repo, and branch are required for autofix commit")
	}
	if strings.TrimSpace(req.ExpectedHead) == "" {
		return nil, errors.New("expected_head commit SHA is required for autofix commit")
	}
	if len(req.Files) == 0 {
		return nil, errors.New("autofix commit requires at least one verified file update")
	}
	msg := strings.TrimSpace(req.CommitMessage)
	if msg == "" {
		msg = "fix: apply verified DevCouncil autofix patch"
	}

	// 1. Resolve base tree from expected head commit.
	commitURL := fmt.Sprintf("%s/repos/%s/%s/git/commits/%s", c.baseURL(), url.PathEscape(req.Owner), url.PathEscape(req.Repo), url.PathEscape(req.ExpectedHead))
	commitRaw, err := c.doGitHubJSON(ctx, http.MethodGet, commitURL, token, nil)
	if err != nil {
		return nil, fmt.Errorf("get base commit for autofix: %w", err)
	}
	var baseCommit struct {
		Tree struct {
			SHA string `json:"sha"`
		} `json:"tree"`
	}
	if err := json.Unmarshal(commitRaw, &baseCommit); err != nil || strings.TrimSpace(baseCommit.Tree.SHA) == "" {
		return nil, errors.New("decode base commit tree SHA failed")
	}

	// 2. Create new tree with verified file contents.
	type treeEntry struct {
		Path    string `json:"path"`
		Mode    string `json:"mode"`
		Type    string `json:"type"`
		Content string `json:"content"`
	}
	entries := make([]treeEntry, 0, len(req.Files))
	for _, f := range req.Files {
		entries = append(entries, treeEntry{
			Path:    f.Path,
			Mode:    "100644",
			Type:    "blob",
			Content: f.Content,
		})
	}
	treesURL := fmt.Sprintf("%s/repos/%s/%s/git/trees", c.baseURL(), url.PathEscape(req.Owner), url.PathEscape(req.Repo))
	treeRaw, err := c.doGitHubJSON(ctx, http.MethodPost, treesURL, token, map[string]any{
		"base_tree": baseCommit.Tree.SHA,
		"tree":      entries,
	})
	if err != nil {
		return nil, fmt.Errorf("create autofix git tree: %w", err)
	}
	var newTree struct {
		SHA string `json:"sha"`
	}
	if err := json.Unmarshal(treeRaw, &newTree); err != nil || strings.TrimSpace(newTree.SHA) == "" {
		return nil, errors.New("decode autofix tree SHA failed")
	}

	// 3. Create new commit parented on ExpectedHead.
	commitsURL := fmt.Sprintf("%s/repos/%s/%s/git/commits", c.baseURL(), url.PathEscape(req.Owner), url.PathEscape(req.Repo))
	newCommitRaw, err := c.doGitHubJSON(ctx, http.MethodPost, commitsURL, token, map[string]any{
		"message": msg,
		"tree":    newTree.SHA,
		"parents": []string{req.ExpectedHead},
	})
	if err != nil {
		return nil, fmt.Errorf("create autofix git commit: %w", err)
	}
	var newCommit struct {
		SHA string `json:"sha"`
	}
	if err := json.Unmarshal(newCommitRaw, &newCommit); err != nil || strings.TrimSpace(newCommit.SHA) == "" {
		return nil, errors.New("decode autofix commit SHA failed")
	}

	// 4. Fast-forward branch ref (force: false).
	refURL := fmt.Sprintf("%s/repos/%s/%s/git/refs/heads/%s", c.baseURL(), url.PathEscape(req.Owner), url.PathEscape(req.Repo), url.PathEscape(req.Branch))
	if _, err := c.doGitHubJSON(ctx, http.MethodPatch, refURL, token, map[string]any{
		"sha":   newCommit.SHA,
		"force": false,
	}); err != nil {
		return nil, fmt.Errorf("update autofix branch ref: %w", err)
	}
	return &AutoFixCommitResponse{CommitSHA: newCommit.SHA}, nil
}

func (c *HTTPGitHubClient) doGitHubJSON(ctx context.Context, method, endpoint, token string, payloadObj any) ([]byte, error) {
	var bodyReader io.Reader
	if payloadObj != nil {
		b, err := json.Marshal(payloadObj)
		if err != nil {
			return nil, err
		}
		bodyReader = bytes.NewReader(b)
	}
	req, err := http.NewRequestWithContext(ctx, method, endpoint, bodyReader)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	if payloadObj != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()

	respBody, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
	if err != nil {
		return nil, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, fmt.Errorf("github %s %s failed (HTTP %d)", method, endpoint, resp.StatusCode)
	}
	return respBody, nil
}

// ListOpenPullRequests returns up to `limit` open pull requests for `owner/repo`
// targeting `baseBranch` (if non-empty), ordered by most recently updated.
func (c *HTTPGitHubClient) ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if limit <= 0 {
		limit = MaxSiblingPRs
	}
	if limit > 100 {
		limit = 100
	}
	q := url.Values{}
	q.Set("state", "open")
	q.Set("sort", "updated")
	q.Set("direction", "desc")
	q.Set("per_page", fmt.Sprintf("%d", limit))
	if base := normalizeBranchRef(baseBranch); base != "" {
		q.Set("base", base)
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls?%s", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), q.Encode())
	var out []OpenPullRequest
	if err := c.doGetJSON(ctx, endpoint, token, &out); err != nil {
		return nil, fmt.Errorf("list open pull requests: %w", err)
	}
	if len(out) > limit {
		out = out[:limit]
	}
	return out, nil
}

// ListPullRequestFiles returns up to `limit` changed files for `pullNumber` in `owner/repo`.
func (c *HTTPGitHubClient) ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if pullNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", pullNumber)
	}
	if limit <= 0 {
		limit = MaxPRFilesPerPR
	}
	if limit > 100 {
		limit = 100
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d/files?per_page=%d",
		c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), pullNumber, limit)
	var out []PullRequestFile
	if err := c.doGetJSON(ctx, endpoint, token, &out); err != nil {
		return nil, fmt.Errorf("list pull request #%d files: %w", pullNumber, err)
	}
	if len(out) > limit {
		out = out[:limit]
	}
	return out, nil
}

func (c *HTTPGitHubClient) doGetJSON(ctx context.Context, endpoint, token string, dst any) error {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, MaxGitHubListResponseBytes))
	if err != nil {
		return err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("github API failed (HTTP %d)", resp.StatusCode)
	}
	if err := json.Unmarshal(body, dst); err != nil {
		return fmt.Errorf("decode github API response: %w", err)
	}
	return nil
}

func normalizeBranchRef(ref string) string {
	trimmed := strings.TrimSpace(ref)
	return strings.TrimPrefix(trimmed, "refs/heads/")
}
