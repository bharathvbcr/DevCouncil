package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"net/url"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gitrev"
)

// CommitStatus is the part of a posted commit status that says what it reports
// and which run posted it.
type CommitStatus struct {
	State     string
	TargetURL string
}

// LatestCommitStatus returns the newest `devcouncil/pr-gate` status on a commit;
// found is false if there is none. GitHub lists statuses newest first, for every
// context together, so the first one with our context is the one that counts.
func (c *GitHubClient) LatestCommitStatus(ctx context.Context, owner, repo, sha string) (latest CommitStatus, found bool, err error) {
	if strings.TrimSpace(owner) == "" || strings.TrimSpace(repo) == "" {
		return CommitStatus{}, false, errors.New("owner and repo are required")
	}
	if !gitrev.IsSHA40(sha) {
		return CommitStatus{}, false, fmt.Errorf("refusing to read commit statuses without a valid 40-hex SHA (got %q)", sha)
	}
	base, err := c.baseURL()
	if err != nil {
		return CommitStatus{}, false, err
	}
	nextURL := fmt.Sprintf("%s/repos/%s/%s/commits/%s/statuses?per_page=100", base, url.PathEscape(owner), url.PathEscape(repo), sha)
	for page := 0; nextURL != "" && page < maxPaginationPages; page++ {
		raw, headers, status, err := c.doRequest(ctx, http.MethodGet, nextURL, nil)
		if err != nil {
			return CommitStatus{}, false, err
		}
		if status < 200 || status >= 300 {
			return CommitStatus{}, false, c.apiError("GET commit statuses", status, raw)
		}
		var statuses []struct {
			State     string `json:"state"`
			Context   string `json:"context"`
			TargetURL string `json:"target_url"`
		}
		if err := json.Unmarshal(raw, &statuses); err != nil {
			return CommitStatus{}, false, fmt.Errorf("decode commit statuses: %w", err)
		}
		for _, s := range statuses {
			if s.Context == StatusContext {
				return CommitStatus{State: s.State, TargetURL: s.TargetURL}, true, nil
			}
		}
		nextURL, err = parseNextLink(headers.Get("Link"), base)
		if err != nil {
			return CommitStatus{}, false, err
		}
	}
	return CommitStatus{}, false, nil
}
