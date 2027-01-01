package prgateapp

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/url"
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

// OwnReviewThreadManager is an optional GitHubClient capability for listing
// pull request review threads (annotated with whether this App's bot authored
// the root comment) and resolving addressed bot threads via GraphQL.
type OwnReviewThreadManager interface {
	ListOwnReviewThreads(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ReviewThread, error)
	ResolveReviewThread(ctx context.Context, token, threadID string) error
}

// PullRequestFileReader is an optional GitHubClient capability: reading a
// bounded file blob at a specific commit SHA from the repository contents API.
type PullRequestFileReader interface {
	ReadPullRequestFile(ctx context.Context, token, owner, repo, ref, path string) ([]byte, error)
}

const maxHeadSourceFileBytes = 2 << 20

var (
	_ PullRequestHeadReader  = (*HTTPGitHubClient)(nil)
	_ OwnReviewCommentLister = (*HTTPGitHubClient)(nil)
	_ OwnReviewThreadManager = (*HTTPGitHubClient)(nil)
	_ PullRequestFileReader  = (*HTTPGitHubClient)(nil)
	_ PullRequestHeadReader  = (*ScrubbingGitHubClient)(nil)
	_ OwnReviewCommentLister = (*ScrubbingGitHubClient)(nil)
	_ OwnReviewThreadManager = (*ScrubbingGitHubClient)(nil)
	_ PullRequestFileReader  = (*ScrubbingGitHubClient)(nil)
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
	// accept overrides the default GitHub JSON Accept header when non-empty.
	accept string
	// maxBytes bounds a successful response body when positive; responses larger
	// than maxBytes fail closed.
	maxBytes int64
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
		accept := r.accept
		if accept == "" {
			accept = "application/vnd.github+json"
		}
		req.Header.Set("Accept", accept)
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
		limit := int64(MaxGitHubListResponseBytes)
		if r.maxBytes > 0 {
			limit = r.maxBytes + 1
		}
		raw, err := io.ReadAll(io.LimitReader(resp.Body, limit))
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
	if r.maxBytes > 0 && int64(len(raw)) > r.maxBytes {
		return nil, fmt.Errorf("github %s: response exceeded %d bytes", r.op, r.maxBytes)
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

// ReadPullRequestFile fetches a bounded raw file blob at commit ref via
// GitHub's repository contents API.
func (c *HTTPGitHubClient) ReadPullRequestFile(ctx context.Context, token, owner, repo, ref, path string) ([]byte, error) {
	owner = strings.TrimSpace(owner)
	repo = strings.TrimSpace(repo)
	if owner == "" || repo == "" {
		return nil, errors.New("owner and repo are required")
	}
	if !gitrev.IsSHA40(ref) {
		return nil, fmt.Errorf("invalid commit ref: %q", ref)
	}
	if err := gitrev.CheckRepoPath(path); err != nil {
		return nil, fmt.Errorf("invalid file path: %w", err)
	}
	segments := strings.Split(path, "/")
	for i, seg := range segments {
		segments[i] = url.PathEscape(seg)
	}
	endpoint := fmt.Sprintf("%s/repos/%s/%s/contents/%s?ref=%s",
		c.baseURL(), url.PathEscape(owner), url.PathEscape(repo), strings.Join(segments, "/"), url.QueryEscape(ref))
	return c.send(ctx, githubRequest{
		op:         "GET contents",
		method:     http.MethodGet,
		endpoint:   endpoint,
		token:      token,
		repeatable: true,
		accept:     "application/vnd.github.raw+json",
		maxBytes:   maxHeadSourceFileBytes,
	})
}

// ListOwnReviewComments lists the inline comments this App's bot user posted.
func (c *HTTPGitHubClient) ListOwnReviewComments(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ExistingReviewComment, error) {
	login, err := c.appBotLogin(ctx)
	if err != nil {
		return nil, err
	}
	return c.prgateClient(token, login).ListPullRequestReviewComments(ctx, owner, repo, pullNumber)
}

const listOwnReviewThreadsQuery = `query($owner: String!, $repo: String!, $number: Int!, $after: String) {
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

const resolveOwnReviewThreadMutation = `mutation($threadId: ID!) {
  resolveReviewThread(input: { threadId: $threadId }) {
    thread {
      id
      isResolved
    }
  }
}`

// ListOwnReviewThreads queries GraphQL `pullRequest.reviewThreads` across pages
// and marks threads whose root comment was authored by this App's bot login.
func (c *HTTPGitHubClient) ListOwnReviewThreads(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ReviewThread, error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return nil, errors.New("owner and repo are required")
	}
	if pullNumber <= 0 {
		return nil, fmt.Errorf("invalid pull request number: %d", pullNumber)
	}
	botLogin, err := c.appBotLogin(ctx)
	if err != nil {
		return nil, err
	}
	var (
		out    []prgate.ReviewThread
		cursor any
	)
	for page := 0; page < 100; page++ {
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
			"number": pullNumber,
			"after":  cursor,
		}
		if err := c.DoGraphQL(ctx, token, listOwnReviewThreadsQuery, vars, &data); err != nil {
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
			out = append(out, prgate.ReviewThread{
				ID:          strings.TrimSpace(node.ID),
				IsResolved:  node.IsResolved,
				IsOutdated:  node.IsOutdated,
				Path:        strings.TrimSpace(node.Path),
				BotAuthored: prgate.BotLoginMatches(authorType, authorLogin, botLogin),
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
func (c *HTTPGitHubClient) ResolveReviewThread(ctx context.Context, token, threadID string) error {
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
	err := c.DoGraphQLMutation(ctx, token, resolveOwnReviewThreadMutation, map[string]any{"threadId": threadID}, &data)
	if err != nil {
		if strings.Contains(strings.ToLower(err.Error()), "already resolved") {
			return nil
		}
		return err
	}
	return nil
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

// ListOwnReviewThreads delegates to Inner if it supports GraphQL thread listing.
func (c *ScrubbingGitHubClient) ListOwnReviewThreads(ctx context.Context, token, owner, repo string, pullNumber int) ([]prgate.ReviewThread, error) {
	if c != nil {
		if inner, ok := c.Inner.(OwnReviewThreadManager); ok {
			return inner.ListOwnReviewThreads(ctx, token, owner, repo, pullNumber)
		}
	}
	return nil, errGitHubCapabilityUnsupported
}

// ResolveReviewThread delegates to Inner if it supports GraphQL thread resolution.
func (c *ScrubbingGitHubClient) ResolveReviewThread(ctx context.Context, token, threadID string) error {
	if c != nil {
		if inner, ok := c.Inner.(OwnReviewThreadManager); ok {
			return inner.ResolveReviewThread(ctx, token, threadID)
		}
	}
	return errGitHubCapabilityUnsupported
}

// ReadPullRequestFile delegates to Inner if it can read file blobs at a commit.
// It reads only, so there is nothing to scrub.
func (c *ScrubbingGitHubClient) ReadPullRequestFile(ctx context.Context, token, owner, repo, ref, path string) ([]byte, error) {
	if c != nil {
		if inner, ok := c.Inner.(PullRequestFileReader); ok {
			return inner.ReadPullRequestFile(ctx, token, owner, repo, ref, path)
		}
	}
	return nil, errGitHubCapabilityUnsupported
}
