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
	"unicode/utf8"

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
	// DefaultAutoFixMaxFiles caps the number of files in a single hosted auto-fix commit.
	DefaultAutoFixMaxFiles = 32
	// DefaultAutoFixMaxBytes caps the total file bytes in a single hosted auto-fix commit.
	DefaultAutoFixMaxBytes = 512 * 1024
	// MaxGitHubListResponseBytes bounds REST list responses from GitHub.
	MaxGitHubListResponseBytes = 4 << 20
)

var (
	// ErrStaleHeadSHA is returned when GitHub rejects a non-force ref update
	// because the PR branch head advanced while the auto-fix patch was running.
	ErrStaleHeadSHA = errors.New("PR head branch advanced before auto-fix commit could be published")
	// ErrPatchRejected is returned when an auto-fix patch violates safety
	// guardrails (binary file, symlink escape, invalid path, or size limit).
	ErrPatchRejected = errors.New("auto-fix patch rejected by safety guardrails")
)

// CheckRunAction is a GitHub Checks API action button shown on a Check Run.
type CheckRunAction struct {
	Label       string `json:"label"`
	Description string `json:"description"`
	Identifier  string `json:"identifier"`
}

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
	Name       string           `json:"name"`
	HeadSHA    string           `json:"head_sha,omitempty"`
	Status     string           `json:"status"`               // queued | in_progress | completed
	Conclusion string           `json:"conclusion,omitempty"` // success | failure | action_required (NEVER neutral on degraded)
	Output     CheckRunOutput   `json:"output"`
	Actions    []CheckRunAction `json:"actions,omitempty"`
}

// CheckRunResponse holds the GitHub Check Run response fields we care about.
type CheckRunResponse struct {
	ID      int64  `json:"id"`
	HTMLURL string `json:"html_url,omitempty"`
}

// AutoFixFileChange describes one validated file addition, modification, or
// deletion to publish via the GitHub Git Data API.
type AutoFixFileChange struct {
	Path    string
	Content []byte
	Mode    string // "100644" (default) or "100755"; symlinks ("120000") and gitlinks ("160000") are rejected
	Deleted bool
}

// AutoFixCommitRequest carries all parameters required to publish a verified
// auto-fix patch as a single commit on `refs/heads/<HeadRef>` with `force: false`.
type AutoFixCommitRequest struct {
	InstallationID int64
	Owner          string
	Repo           string
	HeadRef        string
	ParentSHA      string
	Message        string
	Changes        []AutoFixFileChange
	MaxFiles       int
	MaxBytes       int64
}

// AutoFixCommitResult holds the commit metadata returned after a successful
// non-force ref update.
type AutoFixCommitResult struct {
	CommitSHA string
	TreeSHA   string
	Ref       string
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
// Checks API publishing, and Git Data API auto-fix commit publishing so unit
// tests can inject a mock or `httptest` server.
type GitHubClient interface {
	CreateInstallationToken(ctx context.Context, installationID int64, repoName string) (string, error)
	CreateCheckRun(ctx context.Context, token, owner, repo string, req CheckRunRequest) (*CheckRunResponse, error)
	UpdateCheckRun(ctx context.Context, token, owner, repo string, checkRunID int64, req CheckRunRequest) (*CheckRunResponse, error)
	CreateAutoFixCommit(ctx context.Context, req AutoFixCommitRequest) (*AutoFixCommitResult, error)
	ListOpenPullRequests(ctx context.Context, token, owner, repo, baseBranch string, limit int) ([]OpenPullRequest, error)
	ListPullRequestFiles(ctx context.Context, token, owner, repo string, pullNumber int, limit int) ([]PullRequestFile, error)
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
	return c.createScopedInstallationToken(ctx, installationID, repoName, map[string]string{
		"contents":      "read",
		"checks":        "write",
		"pull_requests": "read",
	})
}

func (c *HTTPGitHubClient) createContentsWriteToken(ctx context.Context, installationID int64, repoName string) (string, error) {
	return c.createScopedInstallationToken(ctx, installationID, repoName, map[string]string{
		"contents": "write",
	})
}

func (c *HTTPGitHubClient) createScopedInstallationToken(ctx context.Context, installationID int64, repoName string, permissions map[string]string) (string, error) {
	if installationID <= 0 {
		return "", fmt.Errorf("invalid GitHub installation ID: %d", installationID)
	}
	jwtToken, err := MintAppJWT(c.AppID, c.PrivateKey, c.now())
	if err != nil {
		return "", err
	}
	reqBody := map[string]any{
		"permissions": permissions,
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

// ValidateAutoFixChanges enforces patch safety guardrails before any GitHub API
// call: rejects empty patches, binary files, symlinks/gitlinks, path escapes,
// duplicate paths, and patches exceeding configured file or byte ceilings.
func ValidateAutoFixChanges(changes []AutoFixFileChange, maxFiles int, maxBytes int64) error {
	if len(changes) == 0 {
		return fmt.Errorf("%w: no file changes to publish", ErrPatchRejected)
	}
	if maxFiles <= 0 {
		maxFiles = DefaultAutoFixMaxFiles
	}
	if maxBytes <= 0 {
		maxBytes = DefaultAutoFixMaxBytes
	}
	if len(changes) > maxFiles {
		return fmt.Errorf("%w: %d changed files exceeds max_files limit %d", ErrPatchRejected, len(changes), maxFiles)
	}
	seen := make(map[string]struct{}, len(changes))
	var totalBytes int64
	for _, ch := range changes {
		p := strings.TrimSpace(ch.Path)
		if p == "" || p != ch.Path {
			return fmt.Errorf("%w: invalid file path %q", ErrPatchRejected, ch.Path)
		}
		if err := gitrev.CheckRepoPath(p); err != nil {
			return fmt.Errorf("%w: unsafe path %q: %v", ErrPatchRejected, p, err)
		}
		for _, seg := range strings.Split(p, "/") {
			if seg == ".git" || seg == ".." || seg == "." || seg == "" {
				return fmt.Errorf("%w: forbidden path segment in %q", ErrPatchRejected, p)
			}
		}
		if _, dup := seen[p]; dup {
			return fmt.Errorf("%w: duplicate file path %q", ErrPatchRejected, p)
		}
		seen[p] = struct{}{}

		mode := strings.TrimSpace(ch.Mode)
		if mode == "" {
			mode = "100644"
		}
		if mode != "100644" && mode != "100755" {
			return fmt.Errorf("%w: unsupported file mode %q for %q (symlinks and gitlinks are prohibited)", ErrPatchRejected, mode, p)
		}
		if !ch.Deleted {
			totalBytes += int64(len(ch.Content))
			if totalBytes > maxBytes {
				return fmt.Errorf("%w: total patch size %d bytes exceeds max_bytes limit %d", ErrPatchRejected, totalBytes, maxBytes)
			}
			if isBinaryContent(ch.Content) {
				return fmt.Errorf("%w: binary file %q is prohibited", ErrPatchRejected, p)
			}
		}
	}
	return nil
}

func isBinaryContent(data []byte) bool {
	if bytes.IndexByte(data, 0) >= 0 {
		return true
	}
	return !utf8.Valid(data)
}

func normalizeHeadBranchRef(raw string) (string, error) {
	ref := strings.TrimSpace(raw)
	if strings.HasPrefix(ref, "refs/heads/") {
		ref = strings.TrimPrefix(ref, "refs/heads/")
	} else if strings.HasPrefix(ref, "refs/") {
		return "", fmt.Errorf("head ref %q must be a branch under refs/heads/", raw)
	}
	if ref == "" || strings.HasPrefix(ref, "/") || strings.HasSuffix(ref, "/") || strings.Contains(ref, "//") || strings.Contains(ref, "..") || strings.Contains(ref, "@{") {
		return "", fmt.Errorf("invalid PR head branch ref %q", raw)
	}
	for _, r := range ref {
		if r <= 0x20 || r == 0x7f || strings.ContainsRune("~^:?*[\\", r) {
			return "", fmt.Errorf("invalid character in PR head branch ref %q", raw)
		}
	}
	return ref, nil
}

func escapeGitRefPath(branch string) string {
	parts := strings.Split(branch, "/")
	for i, part := range parts {
		parts[i] = url.PathEscape(part)
	}
	return strings.Join(parts, "/")
}

// CreateAutoFixCommit mints an ephemeral in-memory `contents: write` token,
// creates Git blobs, a tree, and a commit on top of `req.ParentSHA`, and
// updates `refs/heads/<req.HeadRef>` with `force: false`.
func (c *HTTPGitHubClient) CreateAutoFixCommit(ctx context.Context, req AutoFixCommitRequest) (*AutoFixCommitResult, error) {
	owner := strings.TrimSpace(req.Owner)
	repo := strings.TrimSpace(req.Repo)
	if owner == "" || repo == "" {
		return nil, errors.New("owner and repo are required")
	}
	if !gitrev.IsSHA40(req.ParentSHA) {
		return nil, fmt.Errorf("invalid parent commit SHA: %q", req.ParentSHA)
	}
	branch, err := normalizeHeadBranchRef(req.HeadRef)
	if err != nil {
		return nil, err
	}
	msg := strings.TrimSpace(req.Message)
	if msg == "" {
		return nil, errors.New("commit message is required")
	}
	if err := ValidateAutoFixChanges(req.Changes, req.MaxFiles, req.MaxBytes); err != nil {
		return nil, err
	}

	// Mint an ephemeral in-memory `contents: write` token strictly outside any
	// sandbox subprocess and scoped to this single repository.
	writeToken, err := c.createContentsWriteToken(ctx, req.InstallationID, repo)
	if err != nil {
		return nil, fmt.Errorf("mint contents:write installation token: %w", err)
	}

	// 1. Read parent commit to obtain its base_tree SHA.
	commitURL := fmt.Sprintf("%s/repos/%s/%s/git/commits/%s", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), url.PathEscape(req.ParentSHA))
	var parentCommit struct {
		SHA  string `json:"sha"`
		Tree struct {
			SHA string `json:"sha"`
		} `json:"tree"`
	}
	if _, err := c.doGitHubJSON(ctx, http.MethodGet, commitURL, writeToken, nil, &parentCommit); err != nil {
		return nil, fmt.Errorf("fetch parent commit %s: %w", req.ParentSHA, err)
	}
	if !gitrev.IsSHA40(parentCommit.Tree.SHA) {
		return nil, errors.New("parent commit response missing valid tree SHA")
	}

	// 2. Create Git blobs for each non-deleted file and build tree entries.
	type gitTreeEntry struct {
		Path string  `json:"path"`
		Mode string  `json:"mode"`
		Type string  `json:"type"`
		SHA  *string `json:"sha"`
	}
	blobsURL := fmt.Sprintf("%s/repos/%s/%s/git/blobs", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo))
	entries := make([]gitTreeEntry, 0, len(req.Changes))
	for _, ch := range req.Changes {
		mode := strings.TrimSpace(ch.Mode)
		if mode == "" {
			mode = "100644"
		}
		if ch.Deleted {
			entries = append(entries, gitTreeEntry{
				Path: ch.Path,
				Mode: "100644",
				Type: "blob",
				SHA:  nil,
			})
			continue
		}
		var blobResp struct {
			SHA string `json:"sha"`
		}
		blobReq := map[string]string{
			"content":  base64.StdEncoding.EncodeToString(ch.Content),
			"encoding": "base64",
		}
		if _, err := c.doGitHubJSON(ctx, http.MethodPost, blobsURL, writeToken, blobReq, &blobResp); err != nil {
			return nil, fmt.Errorf("create git blob for %q: %w", ch.Path, err)
		}
		if !gitrev.IsSHA40(blobResp.SHA) {
			return nil, fmt.Errorf("invalid blob SHA returned for %q", ch.Path)
		}
		blobSHA := blobResp.SHA
		entries = append(entries, gitTreeEntry{
			Path: ch.Path,
			Mode: mode,
			Type: "blob",
			SHA:  &blobSHA,
		})
	}

	// 3. Create Git tree anchored on parentCommit.Tree.SHA.
	treesURL := fmt.Sprintf("%s/repos/%s/%s/git/trees", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo))
	var treeResp struct {
		SHA string `json:"sha"`
	}
	treeReq := map[string]any{
		"base_tree": parentCommit.Tree.SHA,
		"tree":      entries,
	}
	if _, err := c.doGitHubJSON(ctx, http.MethodPost, treesURL, writeToken, treeReq, &treeResp); err != nil {
		return nil, fmt.Errorf("create git tree: %w", err)
	}
	if !gitrev.IsSHA40(treeResp.SHA) {
		return nil, errors.New("invalid tree SHA returned by GitHub")
	}

	// 4. Create Git commit with single parent req.ParentSHA.
	commitsURL := fmt.Sprintf("%s/repos/%s/%s/git/commits", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo))
	var newCommitResp struct {
		SHA string `json:"sha"`
	}
	newCommitReq := map[string]any{
		"message": msg,
		"tree":    treeResp.SHA,
		"parents": []string{req.ParentSHA},
	}
	if _, err := c.doGitHubJSON(ctx, http.MethodPost, commitsURL, writeToken, newCommitReq, &newCommitResp); err != nil {
		return nil, fmt.Errorf("create git commit: %w", err)
	}
	if !gitrev.IsSHA40(newCommitResp.SHA) {
		return nil, errors.New("invalid commit SHA returned by GitHub")
	}

	// 5. Update refs/heads/<branch> with force: false (optimistic SHA lock).
	refURL := fmt.Sprintf("%s/repos/%s/%s/git/refs/heads/%s", c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), escapeGitRefPath(branch))
	refReq := map[string]any{
		"sha":   newCommitResp.SHA,
		"force": false,
	}
	status, err := c.doGitHubJSON(ctx, http.MethodPatch, refURL, writeToken, refReq, nil)
	if err != nil {
		if status == http.StatusUnprocessableEntity || status == http.StatusConflict {
			return nil, fmt.Errorf("%w (HTTP %d)", ErrStaleHeadSHA, status)
		}
		return nil, fmt.Errorf("update git ref refs/heads/%s: %w", branch, err)
	}

	return &AutoFixCommitResult{
		CommitSHA: newCommitResp.SHA,
		TreeSHA:   treeResp.SHA,
		Ref:       "refs/heads/" + branch,
	}, nil
}

func (c *HTTPGitHubClient) doGitHubJSON(ctx context.Context, method, endpoint, token string, reqBody any, out any) (int, error) {
	var bodyReader io.Reader
	if reqBody != nil {
		payload, err := json.Marshal(reqBody)
		if err != nil {
			return 0, err
		}
		bodyReader = bytes.NewReader(payload)
	}
	req, err := http.NewRequestWithContext(ctx, method, endpoint, bodyReader)
	if err != nil {
		return 0, err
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
		return 0, err
	}
	defer resp.Body.Close()

	body, err := io.ReadAll(io.LimitReader(resp.Body, 2<<20))
	if err != nil {
		return resp.StatusCode, err
	}
	if resp.StatusCode < 200 || resp.StatusCode >= 300 {
		return resp.StatusCode, fmt.Errorf("github %s %s failed (HTTP %d)", method, endpoint, resp.StatusCode)
	}
	if out != nil {
		if err := json.Unmarshal(body, out); err != nil {
			return resp.StatusCode, fmt.Errorf("decode github response: %w", err)
		}
	}
	return resp.StatusCode, nil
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
