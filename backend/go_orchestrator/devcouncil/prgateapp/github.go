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
	"sync/atomic"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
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
	// MaxMergeQueueEntries bounds merge-queue entries requested per GraphQL query.
	MaxMergeQueueEntries = 100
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
	Text        string               `json:"text,omitempty"`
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

// PullRequestReviewComment is one inline review comment posted on a PR diff.
type PullRequestReviewComment struct {
	Path string `json:"path"`
	Line int    `json:"line"`
	Side string `json:"side,omitempty"` // RIGHT | LEFT
	Body string `json:"body"`
}

// PullRequestReviewRequest is the payload sent to
// `POST /repos/{owner}/{repo}/pulls/{pull_number}/reviews`.
// Event is forced to "COMMENT" — autonomous approval or merging is prohibited.
type PullRequestReviewRequest struct {
	CommitID string                     `json:"commit_id,omitempty"`
	Body     string                     `json:"body,omitempty"`
	Event    string                     `json:"event"` // always "COMMENT"
	Comments []PullRequestReviewComment `json:"comments,omitempty"`
}

// PullRequestReviewResponse holds the GitHub Pull Request Review response fields.
type PullRequestReviewResponse struct {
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

// GraphQLPullRequest holds one open pull request node returned by the single-round-trip
// sibling discovery GraphQL query, including its bounded file list and pagination flag.
type GraphQLPullRequest struct {
	Number           int
	HeadSHA          string
	BaseSHA          string
	Files            []string
	FilesHasNextPage bool
}

// SiblingDiscoverySnapshot holds open pull requests targeting a base branch,
// active GitHub Merge Queue membership for that branch (when available), and
// explicit `pageInfo.hasNextPage` truncation signals.
type SiblingDiscoverySnapshot struct {
	OpenPRs               []GraphQLPullRequest
	OpenPRsHasNextPage    bool
	MergeQueueAvailable   bool
	MergeQueuePRNumbers   []int
	MergeQueueHasNextPage bool
}

// GitHubClient abstracts GitHub App token exchange, Pull Requests read APIs,
// GraphQL sibling/merge-queue discovery, Checks API publishing, inline pull
// request reviews (with their own short-lived pull_requests:write token), and
// separate short-lived write tokens for opt-in verified auto-fix commits, so
// unit tests can inject a mock or `httptest` server.
type GitHubClient interface {
	CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error)
	CreateWriteInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error)
	CreateReviewInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error)
	CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error)
	UpdateCheckRun(ctx context.Context, token, owner, repo string, checkRunID int64, req CheckRunRequest) (*CheckRunResponse, error)
	CreatePullRequestReview(ctx context.Context, token, owner, repo string, pullNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error)
	ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, error)
	ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, error)
	QuerySiblingPRs(ctx context.Context, token, owner, repo, baseBranch string, maxPRs, maxFiles int) (SiblingDiscoverySnapshot, error)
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
// installation access token (`contents: read`, `checks: write`,
// `pull_requests: read`). pull_requests is read-only (#342 sibling PR dedup);
// Stage 2 review comments use CreateReviewInstallationToken instead.
func (c *HTTPGitHubClient) CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return c.createScopedInstallationToken(ctx, installationID, repoName, map[string]string{
		"contents":      "read",
		"checks":        "write",
		"pull_requests": "read",
	})
}

// CreateReviewInstallationToken exchanges an RS256 App JWT for a separate
// short-lived repository-scoped installation token with only
// `pull_requests: write`, minted solely to post Stage 2 COMMENT-only inline
// review comments (#356). The main job token stays `pull_requests: read`.
func (c *HTTPGitHubClient) CreateReviewInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return c.createScopedInstallationToken(ctx, installationID, repoName, map[string]string{
		"pull_requests": "write",
	})
}

// CreateWriteInstallationToken exchanges an RS256 App JWT for a separate
// short-lived repository-scoped installation token with `contents: write` used
// exclusively to push verified opt-in auto-fix commits to non-fork branches.
func (c *HTTPGitHubClient) CreateWriteInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return c.createScopedInstallationToken(ctx, installationID, repoName, map[string]string{
		"contents": "write",
	})
}

func (c *HTTPGitHubClient) createScopedInstallationToken(ctx context.Context, installationID int64, repoName string, perms map[string]string) (string, error) {
	if installationID <= 0 {
		return "", fmt.Errorf("invalid GitHub installation ID: %d", installationID)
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

// CreatePullRequestReview posts scrubbed inline review comments on a pull
// request. Event is strictly forced to "COMMENT" (never approves or merges).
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
	// Hard guardrail: never approve or merge autonomously.
	review.Event = "COMMENT"
	payload, err := json.Marshal(review)
	if err != nil {
		return nil, err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d/reviews", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), pullNumber)
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, endpoint, bytes.NewReader(payload))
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
		return nil, fmt.Errorf("POST pull request review: %w", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 1<<20))
	if err != nil {
		return nil, fmt.Errorf("read pull request review response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return nil, fmt.Errorf("github POST pull request review failed (HTTP %d)", resp.StatusCode)
	}
	var out PullRequestReviewResponse
	if err := json.Unmarshal(body, &out); err != nil {
		return nil, fmt.Errorf("decode pull request review response: %w", err)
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

const siblingDiscoveryWithMergeQueueQuery = `query($owner: String!, $repo: String!, $baseRef: String, $maxPRs: Int!, $maxFiles: Int!, $maxQueueEntries: Int!) {
  repository(owner: $owner, name: $repo) {
    mergeQueue(branch: $baseRef) {
      entries(first: $maxQueueEntries) {
        nodes {
          pullRequest {
            number
          }
        }
        pageInfo {
          hasNextPage
        }
      }
    }
    pullRequests(states: [OPEN], baseRefName: $baseRef, first: $maxPRs, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number
        headRefOid
        baseRefOid
        files(first: $maxFiles) {
          nodes {
            path
          }
          pageInfo {
            hasNextPage
          }
        }
      }
      pageInfo {
        hasNextPage
      }
    }
  }
}`

const siblingDiscoveryFallbackQuery = `query($owner: String!, $repo: String!, $baseRef: String, $maxPRs: Int!, $maxFiles: Int!) {
  repository(owner: $owner, name: $repo) {
    pullRequests(states: [OPEN], baseRefName: $baseRef, first: $maxPRs, orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number
        headRefOid
        baseRefOid
        files(first: $maxFiles) {
          nodes {
            path
          }
          pageInfo {
            hasNextPage
          }
        }
      }
      pageInfo {
        hasNextPage
      }
    }
  }
}`

type graphQLError struct {
	Type    string `json:"type,omitempty"`
	Message string `json:"message"`
}

type graphQLErrors []graphQLError

func (e graphQLErrors) Error() string {
	if len(e) == 0 {
		return "github graphql error"
	}
	msgs := make([]string, 0, len(e))
	for _, item := range e {
		if msg := strings.TrimSpace(item.Message); msg != "" {
			msgs = append(msgs, msg)
		}
	}
	if len(msgs) == 0 {
		return "github graphql error"
	}
	return "github graphql error: " + strings.Join(msgs, "; ")
}

func isMergeQueueSchemaUnsupported(err error) bool {
	var gqlErrs graphQLErrors
	if !errors.As(err, &gqlErrs) || len(gqlErrs) == 0 {
		return false
	}
	for _, item := range gqlErrs {
		msg := strings.ToLower(item.Message)
		if !strings.Contains(msg, "mergequeue") {
			return false
		}
		if item.Type == "FIELD_UNDEFINED" ||
			strings.Contains(msg, "doesn't exist") ||
			strings.Contains(msg, "does not exist") ||
			strings.Contains(msg, "unknown field") ||
			strings.Contains(msg, "cannot query field") {
			continue
		}
		return false
	}
	return true
}

func (c *HTTPGitHubClient) graphqlURL() string {
	base := c.baseURL()
	if strings.HasSuffix(base, "/api/v3") {
		return strings.TrimSuffix(base, "/v3") + "/graphql"
	}
	return base + "/graphql"
}

// DoGraphQL executes a GitHub GraphQL query (`POST /graphql`) authenticated with
// the installation access token and decodes `data` into dst.
func (c *HTTPGitHubClient) DoGraphQL(ctx context.Context, token, query string, variables map[string]any, dst any) error {
	if strings.TrimSpace(token) == "" {
		return errors.New("installation token is empty")
	}
	payload, err := json.Marshal(map[string]any{
		"query":     query,
		"variables": variables,
	})
	if err != nil {
		return err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, c.graphqlURL(), bytes.NewReader(payload))
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("User-Agent", "devcouncil-pr-gate-app")

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return fmt.Errorf("github graphql request: %w", err)
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, MaxGitHubListResponseBytes))
	if err != nil {
		return fmt.Errorf("read github graphql response: %w", err)
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return fmt.Errorf("github graphql failed (HTTP %d)", resp.StatusCode)
	}

	var envelope struct {
		Data   json.RawMessage `json:"data"`
		Errors graphQLErrors   `json:"errors,omitempty"`
	}
	if err := json.Unmarshal(body, &envelope); err != nil {
		return fmt.Errorf("decode github graphql envelope: %w", err)
	}
	if len(envelope.Errors) > 0 {
		return envelope.Errors
	}
	if dst != nil && len(envelope.Data) > 0 {
		if err := json.Unmarshal(envelope.Data, dst); err != nil {
			return fmt.Errorf("decode github graphql data: %w", err)
		}
	}
	return nil
}

type siblingDiscoveryGraphQLData struct {
	Repository *struct {
		MergeQueue *struct {
			Entries *struct {
				Nodes []*struct {
					PullRequest *struct {
						Number int `json:"number"`
					} `json:"pullRequest"`
				} `json:"nodes"`
				PageInfo struct {
					HasNextPage bool `json:"hasNextPage"`
				} `json:"pageInfo"`
			} `json:"entries"`
		} `json:"mergeQueue"`
		PullRequests *struct {
			Nodes []*struct {
				Number     int    `json:"number"`
				HeadRefOid string `json:"headRefOid"`
				BaseRefOid string `json:"baseRefOid"`
				Files      *struct {
					Nodes []*struct {
						Path string `json:"path"`
					} `json:"nodes"`
					PageInfo struct {
						HasNextPage bool `json:"hasNextPage"`
					} `json:"pageInfo"`
				} `json:"files"`
			} `json:"nodes"`
			PageInfo struct {
				HasNextPage bool `json:"hasNextPage"`
			} `json:"pageInfo"`
		} `json:"pullRequests"`
	} `json:"repository"`
}

// QuerySiblingPRs fetches open pull requests targeting `baseBranch`, their
// bounded changed file paths, active merge-queue membership (when available),
// and explicit `pageInfo.hasNextPage` truncation flags in a single GraphQL
// round trip. Falls back to a pull-requests-only GraphQL query on older GitHub
// Enterprise schemas that do not expose `Repository.mergeQueue`.
func (c *HTTPGitHubClient) QuerySiblingPRs(ctx context.Context, token, owner, repo, baseBranch string, maxPRs, maxFiles int) (SiblingDiscoverySnapshot, error) {
	if strings.TrimSpace(token) == "" {
		return SiblingDiscoverySnapshot{}, errors.New("installation token is empty")
	}
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return SiblingDiscoverySnapshot{}, errors.New("owner and repo are required")
	}
	if maxPRs <= 0 {
		maxPRs = MaxSiblingPRs
	}
	if maxPRs > 100 {
		maxPRs = 100
	}
	if maxFiles <= 0 {
		maxFiles = MaxPRFilesPerPR
	}
	if maxFiles > 100 {
		maxFiles = 100
	}

	var baseVar any
	if base := normalizeBranchRef(baseBranch); base != "" {
		baseVar = base
	}
	vars := map[string]any{
		"owner":           strings.TrimSpace(owner),
		"repo":            strings.TrimSpace(repo),
		"baseRef":         baseVar,
		"maxPRs":          maxPRs,
		"maxFiles":        maxFiles,
		"maxQueueEntries": MaxMergeQueueEntries,
	}

	var data siblingDiscoveryGraphQLData
	err := c.DoGraphQL(ctx, token, siblingDiscoveryWithMergeQueueQuery, vars, &data)
	if err != nil && isMergeQueueSchemaUnsupported(err) {
		fallbackVars := map[string]any{
			"owner":    strings.TrimSpace(owner),
			"repo":     strings.TrimSpace(repo),
			"baseRef":  baseVar,
			"maxPRs":   maxPRs,
			"maxFiles": maxFiles,
		}
		data = siblingDiscoveryGraphQLData{}
		err = c.DoGraphQL(ctx, token, siblingDiscoveryFallbackQuery, fallbackVars, &data)
	}
	if err != nil {
		return SiblingDiscoverySnapshot{}, fmt.Errorf("query sibling pull requests: %w", err)
	}
	if data.Repository == nil {
		return SiblingDiscoverySnapshot{}, errors.New("query sibling pull requests: repository not found")
	}

	var snap SiblingDiscoverySnapshot
	if mq := data.Repository.MergeQueue; mq != nil {
		snap.MergeQueueAvailable = true
		if mq.Entries != nil {
			snap.MergeQueueHasNextPage = mq.Entries.PageInfo.HasNextPage
			for _, entry := range mq.Entries.Nodes {
				if entry != nil && entry.PullRequest != nil && entry.PullRequest.Number > 0 {
					snap.MergeQueuePRNumbers = append(snap.MergeQueuePRNumbers, entry.PullRequest.Number)
				}
			}
		}
	}
	if prs := data.Repository.PullRequests; prs != nil {
		snap.OpenPRsHasNextPage = prs.PageInfo.HasNextPage
		for _, node := range prs.Nodes {
			if node == nil || node.Number <= 0 {
				continue
			}
			item := GraphQLPullRequest{
				Number:  node.Number,
				HeadSHA: strings.TrimSpace(node.HeadRefOid),
				BaseSHA: strings.TrimSpace(node.BaseRefOid),
			}
			if node.Files != nil {
				item.FilesHasNextPage = node.Files.PageInfo.HasNextPage
				for _, f := range node.Files.Nodes {
					if f != nil && f.Path != "" {
						item.Files = append(item.Files, f.Path)
					}
				}
			}
			snap.OpenPRs = append(snap.OpenPRs, item)
		}
	}
	return snap, nil
}

// ScrubbingGitHubClient wraps a GitHubClient at the Check Run publish boundary
// so every CreateCheckRun and UpdateCheckRun payload is scrubbed fail-closed
// before leaving the process. Non-egress read methods delegate unchanged.
type ScrubbingGitHubClient struct {
	Inner    GitHubClient
	Scrubber *redact.Scrubber
}

// CreateInstallationToken delegates directly to Inner without alteration.
func (c *ScrubbingGitHubClient) CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	if c == nil || c.Inner == nil {
		return "", errors.New("github client is nil")
	}
	return c.Inner.CreateInstallationToken(ctx, installationID, repoName)
}

// CreateWriteInstallationToken delegates directly to Inner without alteration.
func (c *ScrubbingGitHubClient) CreateWriteInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	if c == nil || c.Inner == nil {
		return "", errors.New("github client is nil")
	}
	return c.Inner.CreateWriteInstallationToken(ctx, installationID, repoName)
}

// CreateReviewInstallationToken delegates directly to Inner without alteration.
func (c *ScrubbingGitHubClient) CreateReviewInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	if c == nil || c.Inner == nil {
		return "", errors.New("github client is nil")
	}
	return c.Inner.CreateReviewInstallationToken(ctx, installationID, repoName)
}

// CreatePullRequestReview scrubs the review body and every inline comment
// fail-closed before publishing via Inner. A comment whose path scrubbing
// alters, or that is not a clean repository path, is dropped. If any scrub
// fails, or no comment survives, nothing is posted and an error is returned.
func (c *ScrubbingGitHubClient) CreatePullRequestReview(ctx context.Context, token, owner, repo string, pullNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	if c == nil || c.Inner == nil {
		return nil, errors.New("github client is nil")
	}
	scrubbed, err := c.scrubPullRequestReview(ctx, req)
	if err != nil {
		return nil, err
	}
	return c.Inner.CreatePullRequestReview(ctx, token, owner, repo, pullNumber, scrubbed)
}

func (c *ScrubbingGitHubClient) scrubPullRequestReview(ctx context.Context, req PullRequestReviewRequest) (PullRequestReviewRequest, error) {
	body, err := c.Scrubber.Scrub(ctx, req.Body)
	if err != nil {
		return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review body: %w", err)
	}
	var comments []PullRequestReviewComment
	for _, cm := range req.Comments {
		scrubbedPath, err := c.Scrubber.Scrub(ctx, cm.Path)
		if err != nil {
			return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review comment path: %w", err)
		}
		if scrubbedPath == "" || scrubbedPath != cm.Path || containsRedactionMarker(scrubbedPath) || gitrev.CheckRepoPath(scrubbedPath) != nil {
			continue
		}
		scrubbedBody, err := c.Scrubber.Scrub(ctx, cm.Body)
		if err != nil {
			return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review comment body: %w", err)
		}
		cm.Body = scrubbedBody
		comments = append(comments, cm)
	}
	if len(req.Comments) > 0 && len(comments) == 0 {
		return PullRequestReviewRequest{}, errors.New("no pull request review comment survived egress scrubbing")
	}
	req.Body = body
	req.Comments = comments
	return req, nil
}

// ListOpenPullRequests delegates directly to Inner without alteration.
func (c *ScrubbingGitHubClient) ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, error) {
	if c == nil || c.Inner == nil {
		return nil, errors.New("github client is nil")
	}
	return c.Inner.ListOpenPullRequests(ctx, token, owner, repo, baseBranch, limit)
}

// QuerySiblingPRs delegates directly to Inner without alteration: it reads
// sibling pull requests and egresses nothing, so there is no text to scrub.
func (c *ScrubbingGitHubClient) QuerySiblingPRs(ctx context.Context, token, owner, repo, baseBranch string, maxPRs, maxFiles int) (SiblingDiscoverySnapshot, error) {
	if c == nil || c.Inner == nil {
		return SiblingDiscoverySnapshot{}, errors.New("github client is nil")
	}
	return c.Inner.QuerySiblingPRs(ctx, token, owner, repo, baseBranch, maxPRs, maxFiles)
}

// ListPullRequestFiles delegates directly to Inner without alteration.
func (c *ScrubbingGitHubClient) ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, error) {
	if c == nil || c.Inner == nil {
		return nil, errors.New("github client is nil")
	}
	return c.Inner.ListPullRequestFiles(ctx, token, owner, repo, pullNumber, limit)
}

// CreateCheckRun scrubs all Check Run egress text fields fail-closed before
// publishing via Inner. If scrubbing fails, a fixed redacted failure Check Run
// with Conclusion="failure" and Annotations=nil is published instead.
func (c *ScrubbingGitHubClient) CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error) {
	if c == nil || c.Inner == nil {
		return nil, errors.New("github client is nil")
	}
	scrubbed, err := c.scrubCheckRunRequest(ctx, req)
	if err != nil {
		scrubbed = failClosedCheckRun(req)
		markEgressScrubFailedClosed(ctx)
	}
	return c.Inner.CreateCheckRun(ctx, token, owner, repo, scrubbed)
}

// UpdateCheckRun scrubs all Check Run egress text fields fail-closed before
// publishing via Inner. If scrubbing fails, a fixed redacted failure Check Run
// with Conclusion="failure" and Annotations=nil is published instead.
func (c *ScrubbingGitHubClient) UpdateCheckRun(ctx context.Context, token, owner, repo string, checkRunID int64, req CheckRunRequest) (*CheckRunResponse, error) {
	if c == nil || c.Inner == nil {
		return nil, errors.New("github client is nil")
	}
	scrubbed, err := c.scrubCheckRunRequest(ctx, req)
	if err != nil {
		scrubbed = failClosedCheckRun(req)
		markEgressScrubFailedClosed(ctx)
	}
	return c.Inner.UpdateCheckRun(ctx, token, owner, repo, checkRunID, scrubbed)
}

func (c *ScrubbingGitHubClient) scrubCheckRunRequest(ctx context.Context, req CheckRunRequest) (CheckRunRequest, error) {
	title, err := c.Scrubber.Scrub(ctx, req.Output.Title)
	if err != nil {
		return CheckRunRequest{}, fmt.Errorf("scrub check run title: %w", err)
	}
	summary, err := c.Scrubber.Scrub(ctx, req.Output.Summary)
	if err != nil {
		return CheckRunRequest{}, fmt.Errorf("scrub check run summary: %w", err)
	}
	summary = enforceMaxSummaryBytes(summary)

	text := req.Output.Text
	if text != "" {
		text, err = c.Scrubber.Scrub(ctx, text)
		if err != nil {
			return CheckRunRequest{}, fmt.Errorf("scrub check run text: %w", err)
		}
	}

	var annotations []CheckRunAnnotation
	if len(req.Output.Annotations) > 0 {
		annotations = make([]CheckRunAnnotation, 0, min(len(req.Output.Annotations), MaxCheckRunAnnotations))
		for _, ann := range req.Output.Annotations {
			if len(annotations) >= MaxCheckRunAnnotations {
				break
			}
			scrubbedPath, err := c.Scrubber.Scrub(ctx, ann.Path)
			if err != nil {
				return CheckRunRequest{}, fmt.Errorf("scrub check run annotation path: %w", err)
			}
			if scrubbedPath == "" || scrubbedPath != ann.Path || containsRedactionMarker(scrubbedPath) || gitrev.CheckRepoPath(scrubbedPath) != nil {
				continue
			}
			scrubbedTitle, err := c.Scrubber.Scrub(ctx, ann.Title)
			if err != nil {
				return CheckRunRequest{}, fmt.Errorf("scrub check run annotation title: %w", err)
			}
			scrubbedMsg, err := c.Scrubber.Scrub(ctx, ann.Message)
			if err != nil {
				return CheckRunRequest{}, fmt.Errorf("scrub check run annotation message: %w", err)
			}
			ann.Path = scrubbedPath
			ann.Title = scrubbedTitle
			ann.Message = scrubbedMsg
			annotations = append(annotations, ann)
		}
		if len(annotations) == 0 {
			annotations = nil
		}
	}

	req.Output = CheckRunOutput{
		Title:       title,
		Summary:     summary,
		Text:        text,
		Annotations: annotations,
	}
	return req, nil
}

func failClosedCheckRun(orig CheckRunRequest) CheckRunRequest {
	name := orig.Name
	if name == "" {
		name = CheckRunName
	}
	return CheckRunRequest{
		Name:       name,
		HeadSHA:    orig.HeadSHA,
		Status:     "completed",
		Conclusion: "failure",
		Output: CheckRunOutput{
			Title:       "DevCouncil: egress scrubbing failed (failing closed)",
			Summary:     "Egress redaction failed before publishing Check Run output; failing closed to prevent secret disclosure.",
			Annotations: nil,
		},
	}
}

func containsRedactionMarker(s string) bool {
	return strings.Contains(s, "[REDACTED") ||
		strings.Contains(s, "[withheld-secret-path]") ||
		strings.Contains(s, "… (")
}

func enforceMaxSummaryBytes(summary string) string {
	const truncMarker = "\n\n_(truncated)_"
	if len(summary) <= MaxCheckRunSummaryBytes {
		return summary
	}
	cut := MaxCheckRunSummaryBytes - len(truncMarker)
	if cut <= 0 {
		return summary[:MaxCheckRunSummaryBytes]
	}
	for cut > 0 && !utf8.RuneStart(summary[cut]) {
		cut--
	}
	return summary[:cut] + truncMarker
}

type egressScrubOutcomeKey struct{}

// egressScrubOutcome reports to the caller of one publish call whether the
// publish boundary replaced its Check Run with the fail-closed one.
type egressScrubOutcome struct{ failed atomic.Bool }

func (o *egressScrubOutcome) failedClosed() bool { return o != nil && o.failed.Load() }

// withEgressScrubOutcome returns a context that records, for the publish call
// made with it, whether boundary scrubbing failed closed.
func withEgressScrubOutcome(ctx context.Context) (context.Context, *egressScrubOutcome) {
	o := &egressScrubOutcome{}
	return context.WithValue(ctx, egressScrubOutcomeKey{}, o), o
}

func markEgressScrubFailedClosed(ctx context.Context) {
	if o, ok := ctx.Value(egressScrubOutcomeKey{}).(*egressScrubOutcome); ok && o != nil {
		o.failed.Store(true)
	}
}
