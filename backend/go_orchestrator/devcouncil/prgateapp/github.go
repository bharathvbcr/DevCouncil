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

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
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
// Checks API publishing, inline pull request review publishing, and scoped
// opt-in branch commits so unit tests can inject a mock or `httptest` server.
//
// SECURITY INVARIANT: Autonomous pull request merging is strictly prohibited.
// GitHubClient must never expose or call pull request merge endpoints.
type GitHubClient interface {
	CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error)
	CreateScopedInstallationToken(ctx context.Context, installationID int64, repoName string, permissions map[string]string) (string, error)
	CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error)
	UpdateCheckRun(ctx context.Context, token, owner, repo string, checkRunID int64, req CheckRunRequest) (*CheckRunResponse, error)
	ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, error)
	ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, error)
	CreatePullRequestReview(ctx context.Context, token, owner, repo string, pullNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error)
	CreateBranchCommit(ctx context.Context, token, owner, repo, branch string, req BranchCommitRequest) (*BranchCommitResponse, error)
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
	return c.CreateScopedInstallationToken(ctx, installationID, repoName, map[string]string{
		"contents":      "read",
		"checks":        "write",
		"pull_requests": "read",
	})
}

// CreateScopedInstallationToken exchanges an RS256 App JWT for a minimally
// scoped repository installation access token. Only allowlisted permissions
// (`contents`, `checks`, `pull_requests`) with `read` or `write` levels are
// permitted. Callers must request `contents: write` only for explicit opt-in
// auto-fix commits on non-fork branches and discard the token immediately.
func (c *HTTPGitHubClient) CreateScopedInstallationToken(ctx context.Context, installationID int64, repoName string, permissions map[string]string) (string, error) {
	if installationID <= 0 {
		return "", fmt.Errorf("invalid GitHub installation ID: %d", installationID)
	}
	if len(permissions) == 0 {
		return "", errors.New("installation token permissions must not be empty")
	}
	validated := make(map[string]string, len(permissions))
	for k, v := range permissions {
		perm := strings.TrimSpace(k)
		level := strings.TrimSpace(v)
		switch perm {
		case "contents":
			if level != "read" && level != "write" {
				return "", fmt.Errorf("unsupported contents permission level %q", level)
			}
		case "checks":
			if level != "read" && level != "write" {
				return "", fmt.Errorf("unsupported checks permission level %q", level)
			}
		case "pull_requests":
			if level != "read" && level != "write" {
				return "", fmt.Errorf("unsupported pull_requests permission level %q", level)
			}
		default:
			return "", fmt.Errorf("refusing non-allowlisted GitHub App permission %q", perm)
		}
		validated[perm] = level
	}
	jwtToken, err := MintAppJWT(c.AppID, c.PrivateKey, c.now())
	if err != nil {
		return "", err
	}
	reqBody := map[string]any{
		"permissions": validated,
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

// CreatePullRequestReview publishes an inline pull request review on
// `owner/repo#pullNumber`. Only `COMMENT` and `REQUEST_CHANGES` events are
// allowed; autonomous approval or merging is prohibited.
func (c *HTTPGitHubClient) CreatePullRequestReview(ctx context.Context, token, owner, repo string, pullNumber int, review PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if pullNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", pullNumber)
	}
	event := strings.ToUpper(strings.TrimSpace(review.Event))
	if event == "" {
		event = "COMMENT"
	}
	if event != "COMMENT" && event != "REQUEST_CHANGES" {
		return nil, fmt.Errorf("refusing unsupported pull request review event %q (only COMMENT or REQUEST_CHANGES allowed)", review.Event)
	}
	review.Event = event
	for i := range review.Comments {
		if err := gitrev.CheckRepoPath(review.Comments[i].Path); err != nil {
			return nil, fmt.Errorf("invalid review comment path %q: %w", review.Comments[i].Path, err)
		}
		if review.Comments[i].Line <= 0 {
			return nil, fmt.Errorf("invalid review comment line %d for %q", review.Comments[i].Line, review.Comments[i].Path)
		}
		if strings.TrimSpace(review.Comments[i].Side) == "" {
			review.Comments[i].Side = "RIGHT"
		}
	}

	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d/reviews", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), pullNumber)
	var out PullRequestReviewResponse
	if err := c.doJSONRequest(ctx, http.MethodPost, endpoint, token, review, &out); err != nil {
		return nil, fmt.Errorf("create pull request review: %w", err)
	}
	return &out, nil
}

// CreateBranchCommit creates one fast-forward commit on `branch` (with
// `force: false`) using the GitHub Git Data API. It never merges pull requests.
func (c *HTTPGitHubClient) CreateBranchCommit(ctx context.Context, token, owner, repo, branch string, req BranchCommitRequest) (*BranchCommitResponse, error) {
	if strings.TrimSpace(token) == "" {
		return nil, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	branch = strings.TrimSpace(strings.TrimPrefix(branch, "refs/heads/"))
	if branch == "" || strings.Contains(branch, "..") {
		return nil, fmt.Errorf("invalid target branch %q", branch)
	}
	if !gitrev.IsSHA40(req.ParentSHA) {
		return nil, fmt.Errorf("invalid parent commit SHA %q", req.ParentSHA)
	}
	if strings.TrimSpace(req.Message) == "" {
		return nil, errors.New("commit message is required")
	}
	if len(req.Files) == 0 {
		return nil, errors.New("at least one file is required for branch commit")
	}

	escapedOwner := url.PathEscape(owner)
	escapedRepo := url.PathEscape(repo)

	// 1. Fetch parent commit to discover its base tree SHA.
	var parentCommit struct {
		Tree struct {
			SHA string `json:"sha"`
		} `json:"tree"`
	}
	parentURL := fmt.Sprintf("%s/repos/%s/%s/git/commits/%s", c.baseURL(), escapedOwner, escapedRepo, url.PathEscape(req.ParentSHA))
	if err := c.doJSONRequest(ctx, http.MethodGet, parentURL, token, nil, &parentCommit); err != nil {
		return nil, fmt.Errorf("fetch parent commit: %w", err)
	}
	if !gitrev.IsSHA40(parentCommit.Tree.SHA) {
		return nil, errors.New("parent commit response missing valid base tree SHA")
	}

	// 2. Create blobs for each modified file.
	type treeEntry struct {
		Path string `json:"path"`
		Mode string `json:"mode"`
		Type string `json:"type"`
		SHA  string `json:"sha"`
	}
	entries := make([]treeEntry, 0, len(req.Files))
	blobsURL := fmt.Sprintf("%s/repos/%s/%s/git/blobs", c.baseURL(), escapedOwner, escapedRepo)
	for _, f := range req.Files {
		if err := gitrev.CheckRepoPath(f.Path); err != nil {
			return nil, fmt.Errorf("invalid commit file path %q: %w", f.Path, err)
		}
		mode := strings.TrimSpace(f.Mode)
		if mode == "" {
			mode = "100644"
		}
		var blobResp struct {
			SHA string `json:"sha"`
		}
		if err := c.doJSONRequest(ctx, http.MethodPost, blobsURL, token, map[string]string{
			"content":  f.Content,
			"encoding": "utf-8",
		}, &blobResp); err != nil {
			return nil, fmt.Errorf("create blob for %s: %w", f.Path, err)
		}
		if !gitrev.IsSHA40(blobResp.SHA) {
			return nil, fmt.Errorf("invalid blob SHA returned for %s", f.Path)
		}
		entries = append(entries, treeEntry{
			Path: f.Path,
			Mode: mode,
			Type: "blob",
			SHA:  blobResp.SHA,
		})
	}

	// 3. Create new tree layered on top of parent's base tree.
	var treeResp struct {
		SHA string `json:"sha"`
	}
	treesURL := fmt.Sprintf("%s/repos/%s/%s/git/trees", c.baseURL(), escapedOwner, escapedRepo)
	if err := c.doJSONRequest(ctx, http.MethodPost, treesURL, token, map[string]any{
		"base_tree": parentCommit.Tree.SHA,
		"tree":      entries,
	}, &treeResp); err != nil {
		return nil, fmt.Errorf("create git tree: %w", err)
	}
	if !gitrev.IsSHA40(treeResp.SHA) {
		return nil, errors.New("invalid git tree SHA returned")
	}

	// 4. Create commit referencing the new tree and parent commit.
	var commitResp BranchCommitResponse
	commitsURL := fmt.Sprintf("%s/repos/%s/%s/git/commits", c.baseURL(), escapedOwner, escapedRepo)
	if err := c.doJSONRequest(ctx, http.MethodPost, commitsURL, token, map[string]any{
		"message": req.Message,
		"tree":    treeResp.SHA,
		"parents": []string{req.ParentSHA},
	}, &commitResp); err != nil {
		return nil, fmt.Errorf("create git commit: %w", err)
	}
	if !gitrev.IsSHA40(commitResp.SHA) {
		return nil, errors.New("invalid git commit SHA returned")
	}

	// 5. Fast-forward update the branch ref (`force: false`).
	refURL := fmt.Sprintf("%s/repos/%s/%s/git/refs/heads/%s", c.baseURL(), escapedOwner, escapedRepo, escapeBranchPath(branch))
	if err := c.doJSONRequest(ctx, http.MethodPatch, refURL, token, map[string]any{
		"sha":   commitResp.SHA,
		"force": false,
	}, nil); err != nil {
		return nil, fmt.Errorf("update branch ref %s: %w", branch, err)
	}

	return &commitResp, nil
}

func escapeBranchPath(branch string) string {
	parts := strings.Split(branch, "/")
	for i, p := range parts {
		parts[i] = url.PathEscape(p)
	}
	return strings.Join(parts, "/")
}

func (c *HTTPGitHubClient) doJSONRequest(ctx context.Context, method, endpoint, token string, reqBody any, out any) error {
	var bodyReader io.Reader
	if reqBody != nil {
		payload, err := json.Marshal(reqBody)
		if err != nil {
			return err
		}
		bodyReader = bytes.NewReader(payload)
	}
	req, err := http.NewRequestWithContext(ctx, method, endpoint, bodyReader)
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	if reqBody != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return fmt.Errorf("read response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("github %s failed (HTTP %d)", method, resp.StatusCode)
	}
	if out != nil && len(bytes.TrimSpace(body)) > 0 {
		if err := json.Unmarshal(body, out); err != nil {
			return fmt.Errorf("decode response: %w", err)
		}
	}
	return nil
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
