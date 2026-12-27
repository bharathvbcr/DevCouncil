package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

// Superseded means GitHub shows it. Everything else must stay an
// ordinary error, because the workflow ends quietly on ErrPullRequestSuperseded.
func TestResolvePullRequestSuperseded(t *testing.T) {
	head, newer, base := strings.Repeat("b", 40), strings.Repeat("d", 40), strings.Repeat("c", 40)
	pr := func(number int, state, sha string, headRepo int) map[string]any {
		return map[string]any{
			"number": number, "state": state,
			"head": map[string]any{"sha": sha, "repo": map[string]any{"id": headRepo}},
			"base": map[string]any{"sha": base, "repo": map[string]any{"id": 100}},
		}
	}
	type prs = []map[string]any
	for _, tc := range []struct {
		name     string
		event    prs // workflow_run.pull_requests
		commit   prs // nil: GitHub fails to answer
		open     prs
		endless  bool // the list of open PRs never ends
		noList   bool // GitHub refuses to list open PRs
		live     map[string]any
		want     bool
		wantText string
	}{
		{name: "matched, then closed", event: prs{pr(7, "open", head, 100)}, live: pr(7, "closed", head, 100), want: true, wantText: "#7 is closed"},
		{name: "matched, then pushed", event: prs{pr(7, "open", head, 100)}, live: pr(7, "open", newer, 100), want: true, wantText: "newer head"},
		{name: "closed before the run", commit: prs{pr(7, "closed", head, 100)}, open: prs{pr(8, "open", newer, 100)}, want: true, wantText: "no open PR"},
		{name: "pushed before the run", commit: prs{pr(7, "open", newer, 100)}, open: prs{pr(7, "open", newer, 100)}, want: true, wantText: "no open PR"},
		{name: "commit lookup failed", want: true, wantText: "no open PR"},

		{name: "matched, other repository", event: prs{pr(7, "open", head, 100)}, live: pr(7, "closed", newer, 666), wantText: "repository IDs"},
		{name: "matched, invalid head", event: prs{pr(7, "open", head, 100)}, live: pr(7, "open", "main", 100), wantText: "head SHA does not match"},
		{name: "matched, unknown state", event: prs{pr(7, "open", head, 100)}, live: pr(7, "", newer, 100), wantText: "is not open"},
		{name: "matched, no answer", event: prs{pr(7, "open", head, 100)}, wantText: "404"},
		{name: "open in another repository only", open: prs{pr(7, "open", head, 666)}, wantText: "found 0"},
		{name: "two open", open: prs{pr(7, "open", head, 100), pr(8, "open", head, 100)}, wantText: "found 2"},
		{name: "list of open PRs failed", noList: true, wantText: "GET open pulls"},
		{name: "incomplete list of open PRs", endless: true, wantText: "found 0"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var url string
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				reply := func(v any) { _ = json.NewEncoder(w).Encode(v) }
				switch {
				case strings.HasSuffix(r.URL.Path, "/commits/"+head+"/pulls") && tc.commit != nil:
					reply(tc.commit)
				case strings.HasSuffix(r.URL.Path, "/pulls"):
					if strings.Contains(r.URL.Path, "/commits/") || tc.noList {
						w.WriteHeader(http.StatusNotFound)
						return
					}
					if tc.endless {
						w.Header().Set("Link", "<"+url+r.URL.Path+`?page=2>; rel="next"`)
					}
					reply(append(prs{}, tc.open...))
				case strings.HasSuffix(r.URL.Path, "/pulls/7") && tc.live != nil:
					reply(tc.live)
				default:
					w.WriteHeader(http.StatusNotFound)
				}
			}))
			defer srv.Close()
			url = srv.URL
			event, _ := json.Marshal(tc.event)
			got, err := (&GitHubClient{APIBase: url, Token: "tok"}).ResolvePullRequest(context.Background(), ResolvePRRequest{
				Owner: "octo", Repo: "repo", HeadSHA: head, HeadRepoID: 100, BaseRepoID: 100, WorkflowRunPRsJSON: string(event),
			})
			if got != nil || err == nil || !strings.Contains(err.Error(), tc.wantText) {
				t.Fatalf("got %+v, %v; want an error with %q", got, err, tc.wantText)
			}
			if errors.Is(err, ErrPullRequestSuperseded) != tc.want {
				t.Fatalf("superseded = %v, want %v: %v", !tc.want, tc.want, err)
			}
		})
	}
}

// The commit must never be left without a status, or with an earlier pass.
func TestValidateAndPostArtifactsSuperseded(t *testing.T) {
	head := strings.Repeat("a", 40)
	for _, statusErr := range []error{nil, errors.New("boom")} {
		client := &fakePostClient{createStatusErr: statusErr}
		err := ValidateAndPostArtifacts(context.Background(), client, PostConfig{
			ArtifactsDir: t.TempDir(), Owner: "octo", Repo: "repo", BaseRepoID: 100,
			WorkflowRunHeadSHA: head, WorkflowRunHeadRepoID: 500, AnalysisResult: "success", Superseded: true,
		})
		if err == nil || errors.Is(err, ErrPullRequestSuperseded) != (statusErr == nil) {
			t.Errorf("status error %v: got %v", statusErr, err)
		}
		if len(client.callOrder) != 1 || client.callOrder[0] != "status:error" || client.statusCalls[0].sha != head {
			t.Errorf("status error %v: wrote %v", statusErr, client.callOrder)
		}
	}
}
