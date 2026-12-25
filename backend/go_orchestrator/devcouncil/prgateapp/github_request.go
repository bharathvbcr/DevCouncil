package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

// errGitHubCapabilityUnsupported means the configured GitHubClient lacks one of
// the optional lookups below.
var errGitHubCapabilityUnsupported = errors.New("github client does not support this lookup")

// PullRequestHeadReader is an optional GitHubClient capability: the commit a
// pull request points at now, which may be newer than the one a job was given.
type PullRequestHeadReader interface {
	PullRequestHeadSHA(ctx context.Context, token, owner, repo string, pullNumber int) (string, error)
}

// OwnReviewCommentLister is an optional GitHubClient capability: the inline
// comments this App itself has posted on a pull request, and no one else's.
type OwnReviewCommentLister interface {
	ListOwnReviewComments(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ExistingReviewComment, error)
}

var (
	_ PullRequestHeadReader  = (*HTTPGitHubClient)(nil)
	_ OwnReviewCommentLister = (*HTTPGitHubClient)(nil)
	_ PullRequestHeadReader  = (*ScrubbingGitHubClient)(nil)
	_ OwnReviewCommentLister = (*ScrubbingGitHubClient)(nil)
)

// githubRequest is one call to the GitHub API.
type githubRequest struct {
	op       string // names the call in errors, e.g. "PATCH check run"
	method   string
	endpoint string
	token    string // installation token or App JWT
	body     any
	// repeatable says that sending the request twice leaves GitHub in the same
	// state as sending it once.
	repeatable bool
	// once turns retries off.
	once bool
}

// send makes the call under the retry rules shared with prgate.GitHubClient and
// returns the body of a successful reply.
func (c *HTTPGitHubClient) send(ctx context.Context, r githubRequest) ([]byte, error) {
	var payload []byte
	if r.body != nil {
		var err error
		if payload, err = json.Marshal(r.body); err != nil {
			return nil, err
		}
	}
	retrier := &prgate.GitHubClient{DisableRetry: r.once, Sleep: c.Sleep, Now: c.Now}
	raw, _, status, err := retrier.Retry(ctx, r.repeatable, func() ([]byte, http.Header, int, error) {
		// Built for every attempt, because sending uses up the body.
		req, err := http.NewRequestWithContext(ctx, r.method, r.endpoint, bytes.NewReader(payload))
		if err != nil {
			return nil, nil, 0, err
		}
		req.Header.Set("Authorization", "Bearer "+r.token)
		req.Header.Set("Accept", "application/vnd.github+json")
		req.Header.Set("X-GitHub-Api-Version", "2022-11-28")
		req.Header.Set("User-Agent", "devcouncil-pr-gate-app")
		if payload != nil {
			req.Header.Set("Content-Type", "application/json")
		}
		resp, err := c.httpClient().Do(req)
		if err != nil {
			return nil, nil, 0, prgate.TransportError(fmt.Errorf("github %s: %w", r.op, err))
		}
		defer resp.Body.Close()
		raw, err := io.ReadAll(io.LimitReader(resp.Body, MaxGitHubListResponseBytes))
		if err != nil {
			return nil, resp.Header, resp.StatusCode, prgate.TransportError(fmt.Errorf("read github %s response: %w", r.op, err))
		}
		return raw, resp.Header, resp.StatusCode, nil
	})
	if err != nil {
		return nil, err
	}
	if status < 200 || status >= 300 {
		return nil, prgate.NewGitHubAPIError(r.op, status, raw, r.token)
	}
	return raw, nil
}

// prgateClient is this client as the CLI's, for the lookups implemented there.
func (c *HTTPGitHubClient) prgateClient(token, botLogin string) *prgate.GitHubClient {
	return &prgate.GitHubClient{
		APIBase: c.APIBase, Token: token, BotLogin: botLogin,
		HTTPClient: c.HTTPClient, Sleep: c.Sleep, Now: c.Now,
	}
}

// PullRequestHeadSHA returns the pull request's current head commit.
func (c *HTTPGitHubClient) PullRequestHeadSHA(ctx context.Context, token, owner, repo string, pullNumber int) (string, error) {
	pr, err := c.prgateClient(token, "").GetPullRequest(ctx, owner, repo, pullNumber)
	if err != nil {
		return "", err
	}
	if !gitrev.IsSHA40(pr.HeadSHA) {
		return "", errors.New("github pull request has no head commit")
	}
	return pr.HeadSHA, nil
}

// ListOwnReviewComments lists the inline comments this App's bot user posted.
func (c *HTTPGitHubClient) ListOwnReviewComments(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ExistingReviewComment, error) {
	login, err := c.appBotLogin(ctx)
	if err != nil {
		return nil, err
	}
	return c.prgateClient(token, login).ListPullRequestReviewComments(ctx, owner, repo, pullNumber)
}

// appBotLogin returns the login GitHub shows on what this App posts. It is
// looked up once: the App's slug only changes when its owner renames it, and
// then a restart picks it up.
func (c *HTTPGitHubClient) appBotLogin(ctx context.Context) (string, error) {
	c.botLoginMu.Lock()
	login := c.botLogin
	c.botLoginMu.Unlock()
	if login != "" {
		return login, nil
	}
	jwt, err := MintAppJWT(c.AppID, c.PrivateKey, c.now())
	if err != nil {
		return "", err
	}
	raw, err := c.send(ctx, githubRequest{
		op: "GET app", method: http.MethodGet, endpoint: c.baseURL() + "/app", token: jwt, repeatable: true,
	})
	if err != nil {
		return "", err
	}
	var app struct {
		Slug string `json:"slug"`
	}
	if err := json.Unmarshal(raw, &app); err != nil {
		return "", fmt.Errorf("decode github app: %w", err)
	}
	slug := strings.TrimSpace(app.Slug)
	if slug == "" {
		return "", errors.New("github app has no slug")
	}
	login = slug + "[bot]"
	c.botLoginMu.Lock()
	c.botLogin = login
	c.botLoginMu.Unlock()
	return login, nil
}

// PullRequestHeadSHA delegates to Inner if it can look the head up. It reads
// only, so there is nothing to scrub.
func (c *ScrubbingGitHubClient) PullRequestHeadSHA(ctx context.Context, token, owner, repo string, pullNumber int) (string, error) {
	if c != nil {
		if inner, ok := c.Inner.(PullRequestHeadReader); ok {
			return inner.PullRequestHeadSHA(ctx, token, owner, repo, pullNumber)
		}
	}
	return "", errGitHubCapabilityUnsupported
}

// ListOwnReviewComments delegates to Inner if it can list them. It reads only,
// so there is nothing to scrub.
func (c *ScrubbingGitHubClient) ListOwnReviewComments(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ExistingReviewComment, error) {
	if c != nil {
		if inner, ok := c.Inner.(OwnReviewCommentLister); ok {
			return inner.ListOwnReviewComments(ctx, token, owner, repo, pullNumber)
		}
	}
	return nil, errGitHubCapabilityUnsupported
}
