package prgate

import (
	"context"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
)

func TestLatestCommitStatus(t *testing.T) {
	sha := strings.Repeat("a", 40)
	const ours, other = StatusContext, "ci/build"
	entry := func(context, state, target string) string {
		return fmt.Sprintf(`{"context":%q,"state":%q,"target_url":%q}`, context, state, target)
	}
	for _, tc := range []struct {
		name  string
		pages []string
		want  CommitStatus
		found bool
	}{
		{"none", []string{`[]`}, CommitStatus{}, false},
		{"only other contexts", []string{`[` + entry(other, "success", "") + `]`}, CommitStatus{}, false},
		{"newest first", []string{`[` + entry(ours, "error", "new") + `,` + entry(ours, "pending", "old") + `]`},
			CommitStatus{State: "error", TargetURL: "new"}, true},
		{"null target", []string{`[{"context":"` + ours + `","state":"success","target_url":null}]`},
			CommitStatus{State: "success"}, true},
		{"second page", []string{`[` + entry(other, "success", "") + `]`, `[` + entry(ours, "pending", "run") + `]`},
			CommitStatus{State: "pending", TargetURL: "run"}, true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var srv *httptest.Server
			srv = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.Method != http.MethodGet || r.URL.Path != "/repos/o/r/commits/"+sha+"/statuses" {
					t.Errorf("unexpected request %s %s", r.Method, r.URL)
				}
				page := 0
				if r.URL.Query().Get("page") == "2" {
					page = 1
				} else if len(tc.pages) > 1 {
					w.Header().Set("Link", "<"+srv.URL+r.URL.Path+`?page=2>; rel="next"`)
				}
				_, _ = w.Write([]byte(tc.pages[page]))
			}))
			defer srv.Close()
			client := &GitHubClient{APIBase: srv.URL, Token: "t"}
			got, found, err := client.LatestCommitStatus(context.Background(), "o", "r", sha)
			if err != nil || got != tc.want || found != tc.found {
				t.Fatalf("got %+v found=%v err=%v, want %+v found=%v", got, found, err, tc.want, tc.found)
			}
		})
	}

	// A failed read must not look like "no status".
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusForbidden)
	}))
	defer srv.Close()
	client := &GitHubClient{APIBase: srv.URL, Token: "t"}
	if _, _, err := client.LatestCommitStatus(context.Background(), "o", "r", sha); err == nil {
		t.Error("a 403 returned no error")
	}
	if _, _, err := client.LatestCommitStatus(context.Background(), "o", "r", "main"); err == nil {
		t.Error("a branch name was accepted as a SHA")
	}
}
