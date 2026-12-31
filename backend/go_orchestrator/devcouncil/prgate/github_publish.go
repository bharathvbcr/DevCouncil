package prgate

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"slices"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

const (
	// DefaultGitHubAPIBase is the production GitHub REST API origin.
	DefaultGitHubAPIBase = "https://api.github.com"

	// DefaultStickyBotLogin is the GitHub Actions bot login required when
	// matching an existing sticky PR comment.
	DefaultStickyBotLogin = "github-actions[bot]"

	// MaxPullRequestReviewBodyBytes caps the summary body of a pull request
	// review, matching the hosted app's Check Run summary cap. The artifact the
	// body comes from may be up to MaxReviewArtifactBytes, far more than GitHub
	// takes in one post.
	MaxPullRequestReviewBodyBytes = 60_000

	pendingStatusDescription = "devcouncil pr-gate: review in progress"

	// withheldStatusDescription stands in for a description that could not be
	// redacted. It must stay a constant.
	withheldStatusDescription = "devcouncil pr-gate: details withheld because redaction failed; not a pass"

	// errorStatusGrace is how long posting an `error` status may go on after its
	// context has ended. A cancelled job is killed after about ten seconds.
	errorStatusGrace = 8 * time.Second

	maxGitHubResponseBytes = 4 << 20
	maxPaginationPages     = 100
)

// GitHubClient is a pure-stdlib net/http client for GitHub REST API operations
// used by `devcouncil pr-gate` (commit statuses, sticky PR comments, PR reviews, and PR lookup).
type GitHubClient struct {
	APIBase    string
	Token      string
	BotLogin   string
	HTTPClient *http.Client
	Scrubber   *redact.Scrubber

	// Marker identifies the sticky comment; empty means StickyMarker.
	Marker string
	// DisableRetry makes every request a single attempt. Progress writes set
	// it: a missed one is better than a late one.
	DisableRetry bool
	// Sleep and Now replace the clock used between attempts, for tests.
	Sleep func(ctx context.Context, d time.Duration) error
	Now   func() time.Time
}

// PullRequestReviewComment is one inline diff comment submitted via
// `POST /repos/{owner}/{repo}/pulls/{pull_number}/reviews`.
type PullRequestReviewComment struct {
	Path string `json:"path"`
	Line int    `json:"line"`
	Side string `json:"side,omitempty"` // LEFT or RIGHT (defaults to RIGHT)
	Body string `json:"body"`

	// Severity orders comments when some must be left out. Never sent.
	Severity string `json:"-"`
	// Fingerprint, from FindingFingerprint, is added to the posted body as a
	// hidden marker after scrubbing. Never sent as a field.
	Fingerprint string `json:"-"`
	// SuggestedPatch is an optional code replacement rendered as a GitHub
	// suggestion block after scrubbing. Never sent as a field.
	SuggestedPatch string `json:"-"`
	// SuggestionApplies says that SuggestedPatch replaces exactly the commented
	// line, so it can be offered with a commit button. Never sent as a field.
	SuggestionApplies bool `json:"-"`
}

// PullRequestReviewRequest is the payload for CreatePullRequestReview.
type PullRequestReviewRequest struct {
	CommitID string                     `json:"commit_id"`
	Body     string                     `json:"body,omitempty"`
	Event    string                     `json:"event,omitempty"` // COMMENT (default)
	Comments []PullRequestReviewComment `json:"comments,omitempty"`

	// Unplaced holds findings that belong on no changed line.
	// PreparePullRequestReview lists them in the body. Never sent as a field.
	Unplaced []PullRequestReviewComment `json:"-"`
}

// PullRequestReviewResponse holds the GitHub Pull Request Review response fields.
type PullRequestReviewResponse struct {
	ID int64 `json:"id"`
}

// PullRequestInfo holds the verified pull request fields used by PR Gate workflows.
type PullRequestInfo struct {
	Number     int    `json:"number"`
	State      string `json:"state"`
	HeadSHA    string `json:"head_sha"`
	BaseSHA    string `json:"base_sha"`
	HeadRepoID int64  `json:"head_repo_id"`
	BaseRepoID int64  `json:"base_repo_id"`
}

// ResolvePRRequest holds the workflow_run metadata used to resolve and verify
// the exact open pull request for a workflow_run event.
type ResolvePRRequest struct {
	Owner              string
	Repo               string
	HeadSHA            string
	HeadRepoID         int64
	BaseRepoID         int64
	WorkflowRunPRsJSON string
}

type apiPullRequest struct {
	Number int    `json:"number"`
	State  string `json:"state"`
	Head   struct {
		SHA  string `json:"sha"`
		Repo *struct {
			ID int64 `json:"id"`
		} `json:"repo"`
	} `json:"head"`
	Base struct {
		SHA  string `json:"sha"`
		Repo *struct {
			ID int64 `json:"id"`
		} `json:"repo"`
	} `json:"base"`
}

func (p apiPullRequest) headRepoID() int64 {
	if p.Head.Repo == nil {
		return 0
	}
	return p.Head.Repo.ID
}

func (p apiPullRequest) baseRepoID() int64 {
	if p.Base.Repo == nil {
		return 0
	}
	return p.Base.Repo.ID
}

// ErrCommentNotFound means the comment to edit no longer exists.
var ErrCommentNotFound = errors.New("github comment not found")

// ErrPullRequestSuperseded means that GitHub shows there is nothing left to
// review: the pull request is no longer open, or it has a newer head commit. It
// is not a pass, and the commit still gets an `error` status. Anything GitHub
// does not show is an ordinary error instead.
var ErrPullRequestSuperseded = errors.New("pull request superseded")

type issueCommentPayload struct {
	Body string `json:"body"`
}

type apiIssueComment struct {
	ID   int64  `json:"id"`
	Body string `json:"body"`
	User struct {
		Login string `json:"login"`
		Type  string `json:"type"`
	} `json:"user"`
}

// SplitRepository splits an "owner/repo" string and validates both segments.
func SplitRepository(fullName string) (string, string, error) {
	trimmed := strings.TrimSpace(fullName)
	parts := strings.Split(trimmed, "/")
	if len(parts) != 2 || parts[0] == "" || parts[1] == "" {
		return "", "", fmt.Errorf("invalid GitHub repository %q (expected owner/repo)", fullName)
	}
	for _, seg := range parts {
		if seg == "." || seg == ".." || strings.ContainsAny(seg, " \t\r\n\\") {
			return "", "", fmt.Errorf("invalid GitHub repository %q (expected owner/repo)", fullName)
		}
	}
	return parts[0], parts[1], nil
}

func (c *GitHubClient) baseURL() (string, error) {
	base := strings.TrimRight(strings.TrimSpace(c.APIBase), "/")
	if base == "" {
		return DefaultGitHubAPIBase, nil
	}
	return validateHTTPSOrLoopbackURL(base, "github-api-base")
}

func (c *GitHubClient) httpClient() *http.Client {
	if c.HTTPClient != nil {
		return c.HTTPClient
	}
	return &http.Client{Timeout: 20 * time.Second}
}

func (c *GitHubClient) botLogin() string {
	if strings.TrimSpace(c.BotLogin) != "" {
		return strings.TrimSpace(c.BotLogin)
	}
	return DefaultStickyBotLogin
}

// marker returns the hidden line that identifies this client's sticky comment.
func (c *GitHubClient) marker() string {
	if strings.TrimSpace(c.Marker) != "" {
		return strings.TrimSpace(c.Marker)
	}
	return StickyMarker
}

// doRequestOnce makes one attempt. Callers use doRequest or doIdempotentRequest,
// which also apply the retry rules.
func (c *GitHubClient) doRequestOnce(ctx context.Context, method, endpoint string, body any) ([]byte, http.Header, int, error) {
	token := strings.TrimSpace(c.Token)
	if token == "" {
		return nil, nil, 0, errors.New("GitHub token is empty")
	}
	var reader io.Reader
	if body != nil {
		payload, err := json.Marshal(body)
		if err != nil {
			return nil, nil, 0, err
		}
		reader = bytes.NewReader(payload)
	}
	req, err := http.NewRequestWithContext(ctx, method, endpoint, reader)
	if err != nil {
		return nil, nil, 0, err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	req.Header.Set("Accept", "application/vnd.github+json")
	req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
	req.Header.Set("User-Agent", "devcouncil-pr-gate")
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}

	resp, err := c.httpClient().Do(req)
	if err != nil {
		return nil, nil, 0, &transportError{fmt.Errorf("github %s %s: %w", method, endpoint, err)}
	}
	defer resp.Body.Close()

	respBody, err := io.ReadAll(io.LimitReader(resp.Body, maxGitHubResponseBytes))
	if err != nil {
		return nil, resp.Header, resp.StatusCode, &transportError{fmt.Errorf("read github response: %w", err)}
	}
	return respBody, resp.Header, resp.StatusCode, nil
}

// CreateCommitStatus posts a commit status strictly on a 40-hex commit SHA
// under the dedicated `devcouncil/pr-gate` context.
func (c *GitHubClient) CreateCommitStatus(ctx context.Context, owner, repo, sha, state, description string) error {
	return c.CreateCommitStatusWithTarget(ctx, owner, repo, sha, state, description, "")
}

// CreateCommitStatusWithTarget is CreateCommitStatus with a link for the
// status's "Details". Like it, it posts results only and refuses `pending`. A
// target that is not an https or loopback URL is left out, not an error: a bad
// link must not cost the pull request its result.
//
// The description is redacted first. If that fails, the commit gets `error` with
// a fixed text, so that it does not keep an older `success`. The error returned
// is then nil only if `error` was what the caller asked for.
//
// An `error` is still posted if ctx has ended, for up to errorStatusGrace, so that
// a cancelled job does not leave an older `success` either. Others are not.
func (c *GitHubClient) CreateCommitStatusWithTarget(ctx context.Context, owner, repo, sha, state, description, targetURL string) error {
	switch state {
	case "success", "failure", "error":
	default:
		return fmt.Errorf("refusing invalid commit status state %q", state)
	}
	scrubbed, scrubErr := c.Scrubber.Scrub(ctx, description)
	errorCtx, cancel := withGrace(ctx, errorStatusGrace)
	defer cancel()
	if scrubErr == nil {
		if state == "error" {
			ctx = errorCtx
		}
		return c.postCommitStatus(ctx, owner, repo, sha, state, scrubbed, targetURL)
	}
	scrubErr = fmt.Errorf("scrub commit status description: %w", scrubErr)
	if err := c.postCommitStatus(errorCtx, owner, repo, sha, "error", withheldStatusDescription, targetURL); err != nil {
		return fmt.Errorf("%w (also failed to post a fixed error status: %w)", scrubErr, err)
	}
	if state == "error" {
		return nil
	}
	return scrubErr
}

// withGrace returns a context that ends grace after ctx does.
func withGrace(ctx context.Context, grace time.Duration) (context.Context, context.CancelFunc) {
	longer, cancel := context.WithCancel(context.WithoutCancel(ctx))
	stop := context.AfterFunc(ctx, func() { time.AfterFunc(grace, cancel) })
	return longer, func() {
		stop()
		cancel()
	}
}

// CreatePendingStatus marks the commit as being reviewed. It is separate from
// CreateCommitStatus so no result path can end up posting `pending`.
func (c *GitHubClient) CreatePendingStatus(ctx context.Context, owner, repo, sha, targetURL string) error {
	return c.postCommitStatus(ctx, owner, repo, sha, "pending", pendingStatusDescription, targetURL)
}

// postCommitStatus sends description as it is: it must be redacted already, or be
// one of this package's constants.
func (c *GitHubClient) postCommitStatus(ctx context.Context, owner, repo, sha, state, description, targetURL string) error {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return errors.New("owner and repo are required")
	}
	if !gitrev.IsSHA40(sha) {
		return fmt.Errorf("refusing to post commit status without a valid 40-hex SHA (got %q)", sha)
	}
	if target, err := validateHTTPSOrLoopbackURL(targetURL, "target_url"); err == nil {
		targetURL = target
	} else {
		targetURL = ""
	}
	base, err := c.baseURL()
	if err != nil {
		return err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/statuses/%s", base, url.PathEscape(owner), url.PathEscape(repo), sha)
	payload := struct {
		State       string `json:"state"`
		Context     string `json:"context"`
		Description string `json:"description"`
		TargetURL   string `json:"target_url,omitempty"`
	}{
		State:       state,
		Context:     StatusContext,
		Description: clampDescription(description),
		TargetURL:   targetURL,
	}
	// Posting the same status twice leaves the commit in the same state.
	raw, _, status, err := c.doIdempotentRequest(ctx, http.MethodPost, endpoint, payload)
	if err != nil {
		return err
	}
	if status < 200 || status >= 300 {
		return c.apiError("POST commit status", status, raw)
	}
	return nil
}

// FindStickyComment looks through all comment pages for the bot-authored
// comment carrying the client's Marker, and returns its ID and body.
// Matching requires BOTH `user.type == "Bot"` + `user.login == BotLogin` AND
// the marker so a PR author cannot hijack updates by planting the marker.
func (c *GitHubClient) FindStickyComment(ctx context.Context, owner, repo string, prNumber int) (id int64, body string, found bool, err error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return 0, "", false, errors.New("owner and repo are required")
	}
	if prNumber <= 0 {
		return 0, "", false, fmt.Errorf("invalid pull request number: %d", prNumber)
	}
	base, err := c.baseURL()
	if err != nil {
		return 0, "", false, err
	}

	nextURL := fmt.Sprintf("%s/repos/%s/%s/issues/%d/comments?per_page=100", base, url.PathEscape(owner), url.PathEscape(repo), prNumber)
	botLogin, marker := c.botLogin(), c.marker()

	for page := 0; nextURL != "" && page < maxPaginationPages; page++ {
		raw, headers, status, err := c.doRequest(ctx, http.MethodGet, nextURL, nil)
		if err != nil {
			return 0, "", false, err
		}
		if status < 200 || status >= 300 {
			return 0, "", false, c.apiError("GET issue comments", status, raw)
		}
		var comments []apiIssueComment
		if err := json.Unmarshal(raw, &comments); err != nil {
			return 0, "", false, fmt.Errorf("decode issue comments: %w", err)
		}
		for _, cm := range comments {
			if cm.User.Type == "Bot" && cm.User.Login == botLogin && strings.Contains(cm.Body, marker) && cm.ID > 0 {
				return cm.ID, cm.Body, true, nil
			}
		}
		nextURL, err = parseNextLink(headers.Get("Link"), base)
		if err != nil {
			return 0, "", false, err
		}
	}
	return 0, "", false, nil
}

// CommentBody returns the body of one comment as it is now. It returns an error
// wrapping ErrCommentNotFound if the comment has been deleted.
func (c *GitHubClient) CommentBody(ctx context.Context, owner, repo string, commentID int64) (string, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return "", errors.New("owner and repo are required")
	}
	if commentID <= 0 {
		return "", fmt.Errorf("invalid comment ID: %d", commentID)
	}
	base, err := c.baseURL()
	if err != nil {
		return "", err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/issues/comments/%d", base, url.PathEscape(owner), url.PathEscape(repo), commentID)
	raw, _, status, err := c.doRequest(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return "", err
	}
	if status == http.StatusNotFound || status == http.StatusGone {
		return "", fmt.Errorf("%w: %w", ErrCommentNotFound, c.apiError("GET issue comment", status, raw))
	}
	if status < 200 || status >= 300 {
		return "", c.apiError("GET issue comment", status, raw)
	}
	var comment apiIssueComment
	if err := json.Unmarshal(raw, &comment); err != nil {
		return "", fmt.Errorf("decode issue comment: %w", err)
	}
	return comment.Body, nil
}

// EditComment replaces the body of one existing comment after fail-closed
// egress scrubbing. It returns an error wrapping ErrCommentNotFound if the
// comment has been deleted, so the caller can fall back to UpsertStickyComment.
func (c *GitHubClient) EditComment(ctx context.Context, owner, repo string, commentID int64, body string) error {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return errors.New("owner and repo are required")
	}
	if commentID <= 0 {
		return fmt.Errorf("invalid comment ID: %d", commentID)
	}
	scrubbedBody, err := c.Scrubber.Scrub(ctx, body)
	if err != nil {
		return fmt.Errorf("scrub comment body: %w", err)
	}
	return c.editComment(ctx, owner, repo, commentID, enforceCommentCap(scrubbedBody))
}

// editComment is EditComment for a body that is already redacted and cut to size.
func (c *GitHubClient) editComment(ctx context.Context, owner, repo string, commentID int64, body string) error {
	base, err := c.baseURL()
	if err != nil {
		return err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/issues/comments/%d", base, url.PathEscape(owner), url.PathEscape(repo), commentID)
	raw, _, status, err := c.doRequest(ctx, http.MethodPatch, endpoint, issueCommentPayload{Body: body})
	if err != nil {
		return err
	}
	if status == http.StatusNotFound || status == http.StatusGone {
		return fmt.Errorf("%w: %w", ErrCommentNotFound, c.apiError("PATCH issue comment", status, raw))
	}
	if status < 200 || status >= 300 {
		return c.apiError("PATCH issue comment", status, raw)
	}
	return nil
}

// UpsertStickyComment scrubs body fail-closed and updates the comment
// FindStickyComment finds, or creates one if there is none.
func (c *GitHubClient) UpsertStickyComment(ctx context.Context, owner, repo string, prNumber int, body string) (int64, bool, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return 0, false, errors.New("owner and repo are required")
	}
	if prNumber <= 0 {
		return 0, false, fmt.Errorf("invalid pull request number: %d", prNumber)
	}
	scrubbedBody, err := scrubMarkedMarkdown(ctx, body, c.marker(), c.Scrubber)
	if err != nil {
		return 0, false, err
	}
	return c.upsertStickyComment(ctx, owner, repo, prNumber, scrubbedBody)
}

// upsertStickyComment is UpsertStickyComment for a body that is already redacted
// and cut to size.
func (c *GitHubClient) upsertStickyComment(ctx context.Context, owner, repo string, prNumber int, scrubbedBody string) (int64, bool, error) {
	existingID, _, found, err := c.FindStickyComment(ctx, owner, repo, prNumber)
	if err != nil {
		return 0, false, err
	}
	if found {
		err := c.editComment(ctx, owner, repo, existingID, scrubbedBody)
		if err == nil {
			return existingID, false, nil
		}
		// Deleted since it was found: post a new one below.
		if !errors.Is(err, ErrCommentNotFound) {
			return 0, false, err
		}
	}

	base, err := c.baseURL()
	if err != nil {
		return 0, false, err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/issues/%d/comments", base, url.PathEscape(owner), url.PathEscape(repo), prNumber)
	raw, _, status, err := c.doRequest(ctx, http.MethodPost, endpoint, issueCommentPayload{Body: scrubbedBody})
	if err != nil {
		return 0, false, err
	}
	if status < 200 || status >= 300 {
		return 0, false, c.apiError("POST issue comment", status, raw)
	}
	var created struct {
		ID int64 `json:"id"`
	}
	_ = json.Unmarshal(raw, &created)
	return created.ID, true, nil
}

func containsReviewRedactionMarker(s string) bool {
	return strings.Contains(s, "[REDACTED") ||
		strings.Contains(s, "[withheld-secret-path]") ||
		strings.Contains(s, "… (")
}

// clampReviewBody cuts a review body of more than limit bytes on a rune boundary
// and says so. A code block that the cut leaves open is closed first, or the note
// would be part of it, so the result can be longer than limit.
func clampReviewBody(body string, limit int) string {
	const marker = "\n\n_(truncated)_"
	cut := max(limit-len(marker), 0)
	for cut > 0 && !utf8.RuneStart(body[cut]) {
		cut--
	}
	return uncoverReviewMarkdown(body[:cut]) + marker
}

// cleanReviewBody cleans a review body and cuts it to size. The cut comes after
// scrubbing, which can lengthen the text and must see whole tokens. It can leave
// half a code span or fence, so what is left is cleaned again. That can make it
// longer, and then the next cut is made that much earlier.
func cleanReviewBody(body string, scrub func(string) (string, error)) (string, error) {
	whole, err := CleanReviewMarkdown(body, scrub)
	if err != nil {
		return "", err
	}
	if len(whole) <= MaxPullRequestReviewBodyBytes {
		return whole, nil
	}
	limit := MaxPullRequestReviewBodyBytes
	for range maxReviewCleanRounds {
		cleaned, err := CleanReviewMarkdown(clampReviewBody(whole, limit), scrub)
		if err != nil {
			return "", err
		}
		over := len(cleaned) - MaxPullRequestReviewBodyBytes
		if over <= 0 {
			return cleaned, nil
		}
		// At most half, because escaping can lengthen the text about fourfold.
		limit -= min(over, limit/2)
	}
	return WithheldReviewText, nil
}

// ScrubPullRequestReviewRequest validates and scrubs a PullRequestReviewRequest
// fail-closed via scrubber (falling back to built-in pure-Go redaction when
// scrubber is nil). Any inline comment whose path mutates under redaction,
// contains redaction markers, fails gitrev.CheckRepoPath, has line <= 0, or
// scrubs to an empty body is dropped. All text is sanitized along with the scrub;
// see CleanReviewMarkdown. The review body is cut to
// MaxPullRequestReviewBodyBytes. A comment's Fingerprint marker is appended
// after scrubbing; scrubbing an already scrubbed request changes nothing.
//
// The result always has the event COMMENT. The commit status carries the verdict,
// and nothing withdraws a REQUEST_CHANGES review once its findings are fixed.
// APPROVE is refused.
func ScrubPullRequestReviewRequest(ctx context.Context, req PullRequestReviewRequest, scrubber *redact.Scrubber) (PullRequestReviewRequest, error) {
	if !gitrev.IsSHA40(req.CommitID) {
		return PullRequestReviewRequest{}, fmt.Errorf("refusing to post pull request review without a valid 40-hex commit_id (got %q)", req.CommitID)
	}
	switch event := strings.TrimSpace(req.Event); event {
	case "", "COMMENT", "REQUEST_CHANGES":
	default:
		return PullRequestReviewRequest{}, fmt.Errorf("refusing invalid pull request review event %q", event)
	}

	scrub := func(text string) (string, error) { return scrubber.Scrub(ctx, text) }
	body, err := cleanReviewBody(req.Body, scrub)
	if err != nil {
		return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review body: %w", err)
	}

	var scrubbedComments []PullRequestReviewComment
	for _, cm := range req.Comments {
		if cm.Line <= 0 {
			continue
		}
		scrubbedPath, err := scrubber.Scrub(ctx, cm.Path)
		if err != nil {
			return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review comment path: %w", err)
		}
		if scrubbedPath == "" || scrubbedPath != cm.Path || containsReviewRedactionMarker(scrubbedPath) || gitrev.CheckRepoPath(scrubbedPath) != nil {
			continue
		}
		// Our marker and authorized suggestion block are set aside so scrubbing
		// neither alters them nor doubles them, and go back on last.
		plainBody := cm.Body
		if marker := FindingMarker(cm.Fingerprint); marker != "" {
			plainBody = strings.TrimSuffix(strings.TrimSpace(plainBody), marker)
		}
		if existingBlock := renderSuggestionBlock(cm.SuggestedPatch, cm.SuggestionApplies); existingBlock != "" {
			plainBody = strings.Replace(plainBody, "\n\n"+existingBlock, "", 1)
			plainBody = strings.TrimSuffix(strings.TrimSpace(plainBody), existingBlock)
		}
		patch, dropped, err := cleanSuggestedPatch(cm.SuggestedPatch, scrub)
		if err != nil {
			return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review comment suggested_patch: %w", err)
		}
		if dropped != "" {
			logDroppedPatch(scrubbedPath, cm.Line, dropped)
		}
		scrubbedBody, err := CleanReviewMarkdown(plainBody, scrub)
		if err != nil {
			return PullRequestReviewRequest{}, fmt.Errorf("scrub pull request review comment body: %w", err)
		}
		if scrubbedBody == "" {
			continue
		}
		side := strings.ToUpper(strings.TrimSpace(cm.Side))
		if side == "" {
			side = "RIGHT"
		}
		if side != "LEFT" && side != "RIGHT" {
			side = "RIGHT"
		}
		if block := renderSuggestionBlock(patch, cm.SuggestionApplies); block != "" {
			scrubbedBody += "\n\n" + block
		}
		if marker := FindingMarker(cm.Fingerprint); marker != "" {
			scrubbedBody += "\n\n" + marker
		}
		scrubbedComments = append(scrubbedComments, PullRequestReviewComment{
			Path:              scrubbedPath,
			Line:              cm.Line,
			Side:              side,
			Body:              scrubbedBody,
			Severity:          cm.Severity,
			Fingerprint:       cm.Fingerprint,
			SuggestedPatch:    patch,
			SuggestionApplies: cm.SuggestionApplies,
		})
	}

	return PullRequestReviewRequest{
		CommitID: req.CommitID,
		Body:     body,
		Event:    "COMMENT",
		Comments: scrubbedComments,
	}, nil
}

// CreatePullRequestReview posts a scrubbed pull request review with inline diff
// comments via `POST /repos/{owner}/{repo}/pulls/{pull_number}/reviews`.
// Fails closed if commit_id is not a 40-hex SHA or if egress scrubbing fails.
func (c *GitHubClient) CreatePullRequestReview(ctx context.Context, owner, repo string, prNumber int, req PullRequestReviewRequest) (*PullRequestReviewResponse, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", prNumber)
	}
	scrubbed, err := ScrubPullRequestReviewRequest(ctx, req, c.Scrubber)
	if err != nil {
		return nil, err
	}
	base, err := c.baseURL()
	if err != nil {
		return nil, err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d/reviews", base, url.PathEscape(owner), url.PathEscape(repo), prNumber)
	raw, _, status, err := c.doRequest(ctx, http.MethodPost, endpoint, scrubbed)
	if err != nil {
		return nil, err
	}
	if status < 200 || status >= 300 {
		return nil, c.apiError("POST pull request review", status, raw)
	}
	var created PullRequestReviewResponse
	_ = json.Unmarshal(raw, &created)
	return &created, nil
}

// ListPullRequestReviewComments returns the inline comments this client's bot
// has posted on a pull request, across all pages. Everyone else's are left out,
// matching on user type and login as FindStickyComment does, so a marker someone
// else wrote can never make a finding look already posted.
func (c *GitHubClient) ListPullRequestReviewComments(ctx context.Context, owner, repo string, prNumber int) ([]ExistingReviewComment, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", prNumber)
	}
	base, err := c.baseURL()
	if err != nil {
		return nil, err
	}
	nextURL := fmt.Sprintf("%s/repos/%s/%s/pulls/%d/comments?per_page=100", base, url.PathEscape(owner), url.PathEscape(repo), prNumber)
	botLogin := c.botLogin()
	var out []ExistingReviewComment
	for page := 0; nextURL != "" && page < maxPaginationPages; page++ {
		raw, headers, status, err := c.doRequest(ctx, http.MethodGet, nextURL, nil)
		if err != nil {
			return nil, err
		}
		if status < 200 || status >= 300 {
			return nil, c.apiError("GET pull request review comments", status, raw)
		}
		var comments []struct {
			apiIssueComment
			NodeID string `json:"node_id"`
			Path   string `json:"path"`
			Line   int    `json:"line"` // null, so 0, once the comment is outdated
		}
		if err := json.Unmarshal(raw, &comments); err != nil {
			return nil, fmt.Errorf("decode pull request review comments: %w", err)
		}
		for _, cm := range comments {
			if cm.User.Type == "Bot" && cm.User.Login == botLogin {
				out = append(out, ExistingReviewComment{ID: cm.ID, NodeID: cm.NodeID, Path: cm.Path, Line: cm.Line, Body: cm.Body})
			}
		}
		nextURL, err = parseNextLink(headers.Get("Link"), base)
		if err != nil {
			return nil, err
		}
	}
	return out, nil
}

const listReviewThreadsGraphQLQuery = `query($owner: String!, $repo: String!, $number: Int!, $after: String) {
  repository(owner: $owner, name: $repo) {
    pullRequest(number: $number) {
      reviewThreads(first: 100, after: $after) {
        pageInfo {
          hasNextPage
          endCursor
        }
        nodes {
          id
          isResolved
          isOutdated
          path
          comments(first: 1) {
            totalCount
            nodes {
              id
              body
              author {
                __typename
                login
              }
            }
          }
        }
      }
    }
  }
}`

const resolveReviewThreadGraphQLMutation = `mutation($threadId: ID!) {
  resolveReviewThread(input: { threadId: $threadId }) {
    thread {
      id
      isResolved
    }
  }
}`

type graphQLErrorItem struct {
	Type    string `json:"type"`
	Message string `json:"message"`
}

func (c *GitHubClient) graphqlEndpoint() (string, error) {
	base, err := c.baseURL()
	if err != nil {
		return "", err
	}
	if strings.HasSuffix(base, "/api/v3") {
		return strings.TrimSuffix(base, "/v3") + "/graphql", nil
	}
	return base + "/graphql", nil
}

func (c *GitHubClient) doGraphQL(ctx context.Context, query string, variables map[string]any, repeatable bool, dst any) error {
	endpoint, err := c.graphqlEndpoint()
	if err != nil {
		return err
	}
	payload := map[string]any{
		"query":     query,
		"variables": variables,
	}
	raw, _, status, err := c.Retry(ctx, repeatable, func() ([]byte, http.Header, int, error) {
		return c.doRequestOnce(ctx, http.MethodPost, endpoint, payload)
	})
	if err != nil {
		return err
	}
	if status < 200 || status >= 300 {
		return c.apiError("POST graphql", status, raw)
	}
	var envelope struct {
		Data   json.RawMessage    `json:"data"`
		Errors []graphQLErrorItem `json:"errors,omitempty"`
	}
	if err := json.Unmarshal(raw, &envelope); err != nil {
		return fmt.Errorf("decode github graphql envelope: %w", err)
	}
	if len(envelope.Errors) > 0 {
		msgs := make([]string, 0, len(envelope.Errors))
		refused := false
		for _, e := range envelope.Errors {
			refused = refused || GraphQLPermissionRefused(e.Type, e.Message)
			if m := strings.TrimSpace(e.Message); m != "" {
				msgs = append(msgs, m)
			}
		}
		if refused {
			return fmt.Errorf("github graphql error: %w: %s", ErrPermissionRefused, strings.Join(msgs, "; "))
		}
		return fmt.Errorf("github graphql error: %s", strings.Join(msgs, "; "))
	}
	if dst != nil && len(envelope.Data) > 0 {
		if err := json.Unmarshal(envelope.Data, dst); err != nil {
			return fmt.Errorf("decode github graphql data: %w", err)
		}
	}
	return nil
}

// ListPullRequestReviewThreads queries GraphQL `pullRequest.reviewThreads`
// across all pages and returns threads with root comment metadata. BotAuthored
// is true only when the root comment was authored by this client's bot login.
func (c *GitHubClient) ListPullRequestReviewThreads(ctx context.Context, owner, repo string, prNumber int) ([]ReviewThread, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", prNumber)
	}
	botLogin := c.botLogin()
	var (
		out    []ReviewThread
		cursor any
	)
	for page := 0; page < maxPaginationPages; page++ {
		var data struct {
			Repository *struct {
				PullRequest *struct {
					ReviewThreads *struct {
						PageInfo struct {
							HasNextPage bool   `json:"hasNextPage"`
							EndCursor   string `json:"endCursor"`
						} `json:"pageInfo"`
						Nodes []*struct {
							ID         string `json:"id"`
							IsResolved bool   `json:"isResolved"`
							IsOutdated bool   `json:"isOutdated"`
							Path       string `json:"path"`
							Comments   *struct {
								TotalCount int `json:"totalCount"`
								Nodes      []*struct {
									ID     string `json:"id"`
									Body   string `json:"body"`
									Author *struct {
										TypeName string `json:"__typename"`
										Login    string `json:"login"`
									} `json:"author"`
								} `json:"nodes"`
							} `json:"comments"`
						} `json:"nodes"`
					} `json:"reviewThreads"`
				} `json:"pullRequest"`
			} `json:"repository"`
		}
		vars := map[string]any{
			"owner":  owner,
			"repo":   repo,
			"number": prNumber,
			"after":  cursor,
		}
		if err := c.doGraphQL(ctx, listReviewThreadsGraphQLQuery, vars, true, &data); err != nil {
			return nil, err
		}
		if data.Repository == nil || data.Repository.PullRequest == nil || data.Repository.PullRequest.ReviewThreads == nil {
			break
		}
		rt := data.Repository.PullRequest.ReviewThreads
		for _, node := range rt.Nodes {
			if node == nil || strings.TrimSpace(node.ID) == "" {
				continue
			}
			var (
				authorType  string
				authorLogin string
				rootBody    string
				rootID      string
				hasReplies  bool
			)
			if node.Comments != nil && len(node.Comments.Nodes) > 0 && node.Comments.Nodes[0] != nil {
				root := node.Comments.Nodes[0]
				rootBody, rootID = root.Body, root.ID
				hasReplies = node.Comments.TotalCount > 1
				if root.Author != nil {
					authorType = root.Author.TypeName
					authorLogin = root.Author.Login
				}
			}
			out = append(out, ReviewThread{
				ID:          strings.TrimSpace(node.ID),
				IsResolved:  node.IsResolved,
				IsOutdated:  node.IsOutdated,
				Path:        strings.TrimSpace(node.Path),
				BotAuthored: BotLoginMatches(authorType, authorLogin, botLogin),
				AuthorLogin: authorLogin,
				RootBody:    rootBody,
				RootNodeID:  rootID,
				HasReplies:  hasReplies,
			})
		}
		if !rt.PageInfo.HasNextPage || strings.TrimSpace(rt.PageInfo.EndCursor) == "" {
			break
		}
		cursor = rt.PageInfo.EndCursor
	}
	return out, nil
}

// ResolveReviewThread resolves a GitHub pull request review thread via a
// non-repeatable GraphQL `resolveReviewThread` mutation. Already-resolved
// threads are treated as benign no-ops.
func (c *GitHubClient) ResolveReviewThread(ctx context.Context, threadID string) error {
	threadID = strings.TrimSpace(threadID)
	if threadID == "" {
		return errors.New("thread ID is required")
	}
	var data struct {
		ResolveReviewThread *struct {
			Thread *struct {
				ID         string `json:"id"`
				IsResolved bool   `json:"isResolved"`
			} `json:"thread"`
		} `json:"resolveReviewThread"`
	}
	err := c.doGraphQL(ctx, resolveReviewThreadGraphQLMutation, map[string]any{"threadId": threadID}, false, &data)
	if err != nil {
		if strings.Contains(strings.ToLower(err.Error()), "already resolved") {
			return nil
		}
		return err
	}
	return nil
}

// GetPullRequest fetches authoritative pull request metadata from GitHub.
func (c *GitHubClient) GetPullRequest(ctx context.Context, owner, repo string, prNumber int) (*PullRequestInfo, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if prNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", prNumber)
	}
	base, err := c.baseURL()
	if err != nil {
		return nil, err
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/pulls/%d", base, url.PathEscape(owner), url.PathEscape(repo), prNumber)
	raw, _, status, err := c.doRequest(ctx, http.MethodGet, endpoint, nil)
	if err != nil {
		return nil, err
	}
	if status < 200 || status >= 300 {
		return nil, c.apiError(fmt.Sprintf("GET pull request #%d", prNumber), status, raw)
	}
	var pr apiPullRequest
	if err := json.Unmarshal(raw, &pr); err != nil {
		return nil, fmt.Errorf("decode pull request #%d: %w", prNumber, err)
	}
	num := pr.Number
	if num == 0 {
		num = prNumber
	}
	return &PullRequestInfo{
		Number:     num,
		State:      pr.State,
		HeadSHA:    pr.Head.SHA,
		BaseSHA:    pr.Base.SHA,
		HeadRepoID: pr.headRepoID(),
		BaseRepoID: pr.baseRepoID(),
	}, nil
}

// ResolvePullRequest performs three-tier fail-closed pull request resolution for
// a workflow_run event:
//  1. Match workflow_run.pull_requests by head.sha, head.repo.id, base.repo.id.
//  2. Fast fallback: GET /repos/{owner}/{repo}/commits/{head_sha}/pulls?per_page=100.
//  3. Full fallback: paginated GET /repos/{owner}/{repo}/pulls?state=open&per_page=100.
//
// Fails closed unless exactly one PR matches, then verifies authoritative live
// PR state, head/base SHAs, and repository IDs via GetPullRequest. The error is
// ErrPullRequestSuperseded if the PR has closed or moved on since the event.
func (c *GitHubClient) ResolvePullRequest(ctx context.Context, req ResolvePRRequest) (*PullRequestInfo, error) {
	if strings.TrimSpace(req.Owner) == "" || strings.TrimSpace(req.Repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if !gitrev.IsSHA40(req.HeadSHA) {
		return nil, errors.New("invalid workflow_run.head_sha")
	}
	if req.HeadRepoID <= 0 {
		return nil, errors.New("invalid workflow_run.head_repository.id")
	}
	if req.BaseRepoID <= 0 {
		return nil, errors.New("invalid base repository id")
	}
	base, err := c.baseURL()
	if err != nil {
		return nil, err
	}

	var matches []apiPullRequest

	// Tier 1: workflow_run.pull_requests (populated for same-repo PRs).
	if raw := strings.TrimSpace(req.WorkflowRunPRsJSON); raw != "" && raw != "null" {
		var wrPRs []apiPullRequest
		if err := json.Unmarshal([]byte(raw), &wrPRs); err != nil {
			return nil, fmt.Errorf("decode workflow_run.pull_requests: %w", err)
		}
		matches = filterMatchingPRs(wrPRs, req.HeadSHA, req.HeadRepoID, req.BaseRepoID, false)
	}

	// Tier 2: fast fallback for fork PRs via commits/{sha}/pulls.
	if len(matches) == 0 {
		endpoint := fmt.Sprintf("%s/repos/%s/%s/commits/%s/pulls?per_page=100", base, url.PathEscape(req.Owner), url.PathEscape(req.Repo), req.HeadSHA)
		raw, _, status, err := c.doRequest(ctx, http.MethodGet, endpoint, nil)
		if err == nil && status >= 200 && status < 300 {
			var commitPRs []apiPullRequest
			if json.Unmarshal(raw, &commitPRs) == nil {
				matches = filterMatchingPRs(commitPRs, req.HeadSHA, req.HeadRepoID, req.BaseRepoID, true)
			}
		}
	}

	// Tier 3: full fallback paginating open pull requests.
	if len(matches) == 0 {
		headIsOpen := false
		nextURL := fmt.Sprintf("%s/repos/%s/%s/pulls?state=open&per_page=100", base, url.PathEscape(req.Owner), url.PathEscape(req.Repo))
		for page := 0; nextURL != "" && page < maxPaginationPages; page++ {
			raw, headers, status, err := c.doRequest(ctx, http.MethodGet, nextURL, nil)
			if err != nil {
				return nil, err
			}
			if status < 200 || status >= 300 {
				return nil, c.apiError("GET open pulls", status, raw)
			}
			var openPRs []apiPullRequest
			if err := json.Unmarshal(raw, &openPRs); err != nil {
				return nil, fmt.Errorf("decode open pulls: %w", err)
			}
			matches = append(matches, filterMatchingPRs(openPRs, req.HeadSHA, req.HeadRepoID, req.BaseRepoID, true)...)
			headIsOpen = headIsOpen || slices.ContainsFunc(openPRs, func(pr apiPullRequest) bool { return pr.Head.SHA == req.HeadSHA })
			nextURL, err = parseNextLink(headers.Get("Link"), base)
			if err != nil {
				return nil, err
			}
		}
		// The event came from a PR with this head. If the complete list of open
		// PRs has none, not even from another repository, that PR has closed or
		// moved on.
		if !headIsOpen && nextURL == "" {
			return nil, fmt.Errorf("%w: no open PR has this head commit", ErrPullRequestSuperseded)
		}
	}

	if len(matches) != 1 {
		return nil, fmt.Errorf("expected exactly 1 matching open PR for workflow_run head SHA and repo ID (found %d)", len(matches))
	}
	prNumber := matches[0].Number
	if prNumber <= 0 {
		return nil, errors.New("invalid matched PR number")
	}

	// Fetch authoritative live PR details directly from GitHub API.
	live, err := c.GetPullRequest(ctx, req.Owner, req.Repo, prNumber)
	if err != nil {
		return nil, err
	}
	// Before the superseded check, so that only the PR of this event can pass it.
	if live.HeadRepoID != req.HeadRepoID || live.BaseRepoID != req.BaseRepoID {
		return nil, errors.New("live PR repository IDs do not match workflow_run")
	}
	if err := supersededError(live, req.HeadSHA); err != nil {
		return nil, err
	}
	if live.State != "open" {
		return nil, fmt.Errorf("matched PR #%d is not open", prNumber)
	}
	if !gitrev.IsSHA40(live.HeadSHA) || live.HeadSHA != req.HeadSHA {
		return nil, errors.New("live PR head SHA does not match workflow_run.head_sha")
	}
	if !gitrev.IsSHA40(live.BaseSHA) {
		return nil, errors.New("invalid live PR base SHA")
	}
	return live, nil
}

// supersededError returns ErrPullRequestSuperseded if live is closed or has
// another valid head than headSHA, and nil if it does not clearly say either.
func supersededError(live *PullRequestInfo, headSHA string) error {
	switch {
	case live.State == "closed":
		return fmt.Errorf("%w: PR #%d is closed", ErrPullRequestSuperseded, live.Number)
	case live.State == "open" && gitrev.IsSHA40(live.HeadSHA) && live.HeadSHA != headSHA:
		return fmt.Errorf("%w: PR #%d has a newer head commit", ErrPullRequestSuperseded, live.Number)
	}
	return nil
}

func filterMatchingPRs(prs []apiPullRequest, headSHA string, headRepoID, baseRepoID int64, requireOpen bool) []apiPullRequest {
	var out []apiPullRequest
	for _, pr := range prs {
		if requireOpen && pr.State != "open" {
			continue
		}
		if pr.Head.SHA == headSHA && pr.headRepoID() == headRepoID && pr.baseRepoID() == baseRepoID {
			out = append(out, pr)
		}
	}
	return out
}

// parseNextLink extracts the rel="next" URL from a GitHub Link header and
// verifies it stays on the same scheme and host as baseURL.
func parseNextLink(linkHeader, baseURL string) (string, error) {
	if strings.TrimSpace(linkHeader) == "" {
		return "", nil
	}
	baseParsed, err := url.Parse(baseURL)
	if err != nil {
		return "", err
	}
	for _, part := range strings.Split(linkHeader, ",") {
		sections := strings.Split(strings.TrimSpace(part), ";")
		if len(sections) < 2 {
			continue
		}
		rawURL := strings.TrimSpace(sections[0])
		if !strings.HasPrefix(rawURL, "<") || !strings.HasSuffix(rawURL, ">") {
			continue
		}
		isNext := false
		for _, param := range sections[1:] {
			if strings.TrimSpace(param) == `rel="next"` {
				isNext = true
				break
			}
		}
		if !isNext {
			continue
		}
		candidate := rawURL[1 : len(rawURL)-1]
		parsed, err := url.Parse(candidate)
		if err != nil {
			return "", fmt.Errorf("invalid pagination Link URL: %w", err)
		}
		if !parsed.IsAbs() {
			parsed = baseParsed.ResolveReference(parsed)
		}
		if parsed.Scheme != baseParsed.Scheme || !strings.EqualFold(parsed.Host, baseParsed.Host) {
			return "", errors.New("refusing cross-origin pagination Link URL")
		}
		return parsed.String(), nil
	}
	return "", nil
}
