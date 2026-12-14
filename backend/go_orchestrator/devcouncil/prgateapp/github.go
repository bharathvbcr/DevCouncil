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
	ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, bool, error)
	ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, bool, error)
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
	if installationID <= 0 {
		return "", fmt.Errorf("invalid GitHub installation ID: %d", installationID)
	}
	jwtToken, err := MintAppJWT(c.AppID, c.PrivateKey, c.now())
	if err != nil {
		return "", err
	}
	reqBody := map[string]any{
		"permissions": map[string]string{
			"contents":      "read",
			"checks":        "write",
			"pull_requests": "read",
		},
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
// targeting `baseBranch` (if non-empty), ordered by most recently updated, and
// reports whether the response was truncated (either by a Link `rel="next"`
// pagination header or by exceeding `limit`).
func (c *HTTPGitHubClient) ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, bool, error) {
	if strings.TrimSpace(token) == "" {
		return nil, false, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, false, errors.New("owner and repo are required")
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
	hasNext, err := c.doGetJSON(ctx, endpoint, token, &out)
	if err != nil {
		return nil, false, fmt.Errorf("list open pull requests: %w", err)
	}
	truncated := hasNext
	if len(out) > limit {
		out = out[:limit]
		truncated = true
	}
	return out, truncated, nil
}

// ListPullRequestFiles returns up to `limit` changed files for `pullNumber` in
// `owner/repo` and reports whether the response was truncated (either by a Link
// `rel="next"` pagination header or by exceeding `limit`).
func (c *HTTPGitHubClient) ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, bool, error) {
	if strings.TrimSpace(token) == "" {
		return nil, false, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, false, errors.New("owner and repo are required")
	}
	if pullNumber <= 0 {
		return nil, false, fmt.Errorf("invalid pull request number: %d", pullNumber)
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
	hasNext, err := c.doGetJSON(ctx, endpoint, token, &out)
	if err != nil {
		return nil, false, fmt.Errorf("list pull request #%d files: %w", pullNumber, err)
	}
	truncated := hasNext
	if len(out) > limit {
		out = out[:limit]
		truncated = true
	}
	return out, truncated, nil
}

func (c *HTTPGitHubClient) doGetJSON(ctx context.Context, endpoint, token string, dst any) (bool, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return false, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return false, err
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, MaxGitHubListResponseBytes))
	if err != nil {
		return false, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return false, fmt.Errorf("github API failed (HTTP %d)", resp.StatusCode)
	}
	if err := json.Unmarshal(body, dst); err != nil {
		return false, fmt.Errorf("decode github API response: %w", err)
	}
	return hasNextLink(resp.Header.Values("Link")), nil
}

// hasNextLink reports whether any RFC 8288 HTTP Link header value advertises
// a `rel="next"` (or unquoted `rel=next`) pagination link.
func hasNextLink(headers []string) bool {
	for _, header := range headers {
		// Split comma-separated link entries while ignoring commas inside <...>.
		inAngle := false
		start := 0
		for i := 0; i <= len(header); i++ {
			if i < len(header) {
				switch header[i] {
				case '<':
					inAngle = true
					continue
				case '>':
					inAngle = false
					continue
				case ',':
					if inAngle {
						continue
					}
				default:
					continue
				}
			}
			entry := strings.TrimSpace(header[start:i])
			start = i + 1
			if entry == "" {
				continue
			}
			gt := strings.IndexByte(entry, '>')
			if gt < 0 {
				continue
			}
			for _, param := range strings.Split(entry[gt+1:], ";") {
				param = strings.TrimSpace(param)
				eq := strings.IndexByte(param, '=')
				if eq < 0 {
					continue
				}
				key := strings.TrimSpace(param[:eq])
				if !strings.EqualFold(key, "rel") {
					continue
				}
				val := strings.TrimSpace(param[eq+1:])
				if len(val) >= 2 && val[0] == '"' && val[len(val)-1] == '"' {
					val = val[1 : len(val)-1]
				}
				for _, rel := range strings.Fields(val) {
					if strings.EqualFold(rel, "next") {
						return true
					}
				}
			}
		}
	}
	return false
}

func normalizeBranchRef(ref string) string {
	trimmed := strings.TrimSpace(ref)
	return strings.TrimPrefix(trimmed, "refs/heads/")
}
