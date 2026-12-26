package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"slices"
	"strings"
	"testing"
)

// GraphQL gives a renamed file only its new path, so the pull request that
// renames old.go and the one that edits it share no listed path.
func TestSiblingDiscoveryMatchesRenamedFiles(t *testing.T) {
	const (
		siblingSHA = "3333333333333333333333333333333333333333"
		renaming   = `{"path":"new.go","changeType":"RENAMED"}`
		editing    = `{"path":"old.go","changeType":"MODIFIED"}`
		unrelated  = `{"path":"else.go","changeType":"MODIFIED"}`
	)
	for _, tc := range []struct {
		name         string
		target       string
		sibling      string
		restStatus   int
		wantSibling  bool
		wantDegraded []string
	}{
		{"target renames", renaming, editing, http.StatusOK, true, nil},
		{"sibling renames", editing, renaming, http.StatusOK, true, nil},
		{"unrelated edit", renaming, unrelated, http.StatusOK, false, nil},
		{"target files unavailable", renaming, editing, http.StatusBadGateway, false, []string{"list_target_pr_files_failed"}},
		{"sibling files unavailable", editing, renaming, http.StatusBadGateway, false, []string{"list_sibling_pr_files_failed_pr_9"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			api := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if strings.HasSuffix(r.URL.Path, "/files") {
					w.WriteHeader(tc.restStatus)
					_, _ = io.WriteString(w, `[{"filename":"new.go","status":"renamed","previous_filename":"old.go"}]`)
					return
				}
				var req struct {
					Query string `json:"query"`
				}
				if err := json.NewDecoder(r.Body).Decode(&req); err != nil || !strings.Contains(req.Query, "changeType") {
					t.Errorf("sibling query does not ask for changeType (%v)", err)
				}
				pr := func(number int, head, file string) string {
					return fmt.Sprintf(`{"number":%d,"headRefOid":%q,"baseRefOid":%q,"files":{"nodes":[%s],"pageInfo":{"hasNextPage":false}}}`,
						number, head, testBaseSHA, file)
				}
				_, _ = fmt.Fprintf(w, `{"data":{"repository":{"mergeQueue":null,"pullRequests":{"nodes":[%s,%s],"pageInfo":{"hasNextPage":false}}}}}`,
					pr(42, testHeadSHA, tc.target), pr(9, siblingSHA, tc.sibling))
			}))
			defer api.Close()
			srv := NewServer(ServerConfig{WebhookSecret: testSecret, GitHub: &HTTPGitHubClient{APIBase: api.URL}})
			defer srv.Shutdown(context.Background())

			siblings, inspected, degraded := srv.discoverSiblingPRs(context.Background(), "token",
				prGateJob{eventType: "pull_request", owner: "acme", repoName: "widget", pullNumber: 42, baseRef: "main"})
			if inspected != 1 || !slices.Equal(degraded, tc.wantDegraded) {
				t.Fatalf("inspected=%d degraded=%v, want 1 and %v", inspected, degraded, tc.wantDegraded)
			}
			if got := len(siblings) == 1; got != tc.wantSibling {
				t.Fatalf("siblings = %+v, want selected=%v", siblings, tc.wantSibling)
			}
			if tc.wantSibling && !slices.Equal(siblings[0].OverlappingPaths, []string{"old.go"}) {
				t.Fatalf("overlapping paths = %v, want [old.go]", siblings[0].OverlappingPaths)
			}
		})
	}
}

func TestDedupTitleCountsComparedSiblings(t *testing.T) {
	srv := NewServer(ServerConfig{WebhookSecret: testSecret})
	defer srv.Shutdown(context.Background())
	check := srv.buildDedupCheckRun(context.Background(), testHeadSHA, DedupReport{InspectedSiblings: 3, FetchedSiblings: 1})
	if want := "DevCouncil PR Dedup: clean (1 of 3 open sibling PR(s) compared)"; check.Output.Title != want {
		t.Fatalf("title = %q, want %q", check.Output.Title, want)
	}
}
