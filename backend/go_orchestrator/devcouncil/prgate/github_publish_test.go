package prgate

import (
	"context"
	"encoding/json"
	"fmt"
	"maps"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestCreateCommitStatus(t *testing.T) {
	sha := strings.Repeat("a", 40)
	var gotPath, gotAuth string
	var gotBody map[string]string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotPath = r.URL.Path
		gotAuth = r.Header.Get("Authorization")
		if err := json.NewDecoder(r.Body).Decode(&gotBody); err != nil {
			t.Fatalf("decode body: %v", err)
		}
		w.WriteHeader(http.StatusCreated)
		_, _ = w.Write([]byte(`{"id":1}`))
	}))
	defer srv.Close()

	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}
	longDesc := strings.Repeat("x", 200)
	if err := client.CreateCommitStatus(context.Background(), "octo", "repo", sha, "success", longDesc); err != nil {
		t.Fatalf("CreateCommitStatus: %v", err)
	}
	if gotPath != "/repos/octo/repo/statuses/"+sha {
		t.Fatalf("path = %q", gotPath)
	}
	if gotAuth != "Bearer ghs_test" {
		t.Fatalf("auth = %q", gotAuth)
	}
	if gotBody["state"] != "success" || gotBody["context"] != StatusContext {
		t.Fatalf("body = %+v", gotBody)
	}
	if len([]rune(gotBody["description"])) > MaxStatusDescription {
		t.Fatalf("description not clamped: len=%d", len([]rune(gotBody["description"])))
	}

	if err := client.CreateCommitStatus(context.Background(), "octo", "repo", "not-a-sha", "success", "ok"); err == nil {
		t.Fatal("expected error for invalid SHA")
	}
	if err := client.CreateCommitStatus(context.Background(), "octo", "repo", sha, "neutral", "ok"); err == nil {
		t.Fatal("expected error for invalid status state")
	}
}

func TestUpsertStickyCommentPaginationAndBotCheck(t *testing.T) {
	var patchedID string
	var postedBody string
	var srvURL string

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/issues/42/comments":
			page := r.URL.Query().Get("page")
			if page == "" || page == "1" {
				// Page 1 has a spoofed user comment with the sticky marker (must be ignored!).
				w.Header().Set("Link", fmt.Sprintf(`<%s/repos/octo/repo/issues/42/comments?per_page=100&page=2>; rel="next"`, srvURL))
				_ = json.NewEncoder(w).Encode([]map[string]any{
					{
						"id":   100,
						"body": StickyMarker + "\nspoofed by PR author",
						"user": map[string]string{"type": "User", "login": "attacker"},
					},
					{
						"id":   101,
						"body": StickyMarker + "\nwrong bot",
						"user": map[string]string{"type": "Bot", "login": "other-bot[bot]"},
					},
				})
				return
			}
			if page == "2" {
				_ = json.NewEncoder(w).Encode([]map[string]any{
					{
						"id":   202,
						"body": StickyMarker + "\nreal bot comment",
						"user": map[string]string{"type": "Bot", "login": DefaultStickyBotLogin},
					},
				})
				return
			}
		case r.Method == http.MethodPatch && r.URL.Path == "/repos/octo/repo/issues/comments/202":
			patchedID = "202"
			var body struct {
				Body string `json:"body"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			postedBody = body.Body
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":202}`))
			return
		case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/issues/43/comments":
			_ = json.NewEncoder(w).Encode([]map[string]any{})
			return
		case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/issues/43/comments":
			var body struct {
				Body string `json:"body"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			postedBody = body.Body
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":303}`))
			return
		}
		t.Fatalf("unexpected request: %s %s", r.Method, r.URL.String())
	}))
	defer srv.Close()
	srvURL = srv.URL

	client := &GitHubClient{APIBase: srv.URL, Token: "tok"}

	// Updates page-2 bot comment, ignoring spoofed page-1 comments.
	id, created, err := client.UpsertStickyComment(context.Background(), "octo", "repo", 42, StickyMarker+"\nupdated")
	if err != nil {
		t.Fatalf("UpsertStickyComment update: %v", err)
	}
	if id != 202 || created || patchedID != "202" || postedBody != StickyMarker+"\nupdated" {
		t.Fatalf("id=%d created=%v patchedID=%q body=%q", id, created, patchedID, postedBody)
	}

	// Creates new comment when none exists.
	id2, created2, err := client.UpsertStickyComment(context.Background(), "octo", "repo", 43, StickyMarker+"\nnew")
	if err != nil {
		t.Fatalf("UpsertStickyComment create: %v", err)
	}
	if id2 != 303 || !created2 || postedBody != StickyMarker+"\nnew" {
		t.Fatalf("id=%d created=%v body=%q", id2, created2, postedBody)
	}
}

func TestResolvePullRequestThreeTiersAndAmbiguity(t *testing.T) {
	headSHA := strings.Repeat("b", 40)
	baseSHA := strings.Repeat("c", 40)

	t.Run("tier 1 workflow_run.pull_requests match", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path != "/repos/octo/repo/pulls/12" {
				t.Fatalf("unexpected path: %s", r.URL.Path)
			}
			_ = json.NewEncoder(w).Encode(map[string]any{
				"number": 12,
				"state":  "open",
				"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 100}},
				"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
			})
		}))
		defer srv.Close()

		wrJSON := fmt.Sprintf(`[{"number":12,"head":{"sha":%q,"repo":{"id":100}},"base":{"repo":{"id":100}}}]`, headSHA)
		client := &GitHubClient{APIBase: srv.URL, Token: "tok"}
		pr, err := client.ResolvePullRequest(context.Background(), ResolvePRRequest{
			Owner:              "octo",
			Repo:               "repo",
			HeadSHA:            headSHA,
			HeadRepoID:         100,
			BaseRepoID:         100,
			WorkflowRunPRsJSON: wrJSON,
		})
		if err != nil {
			t.Fatalf("ResolvePullRequest tier 1: %v", err)
		}
		if pr.Number != 12 || pr.BaseSHA != baseSHA {
			t.Fatalf("pr = %+v", pr)
		}
	})

	t.Run("tier 2 commits/{sha}/pulls fork fallback", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/repos/octo/repo/commits/" + headSHA + "/pulls":
				_ = json.NewEncoder(w).Encode([]map[string]any{
					{
						"number": 55,
						"state":  "open",
						"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 999}},
						"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
					},
				})
			case "/repos/octo/repo/pulls/55":
				_ = json.NewEncoder(w).Encode(map[string]any{
					"number": 55,
					"state":  "open",
					"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 999}},
					"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
				})
			default:
				t.Fatalf("unexpected path: %s", r.URL.Path)
			}
		}))
		defer srv.Close()

		client := &GitHubClient{APIBase: srv.URL, Token: "tok"}
		pr, err := client.ResolvePullRequest(context.Background(), ResolvePRRequest{
			Owner:              "octo",
			Repo:               "repo",
			HeadSHA:            headSHA,
			HeadRepoID:         999,
			BaseRepoID:         100,
			WorkflowRunPRsJSON: "[]",
		})
		if err != nil {
			t.Fatalf("ResolvePullRequest tier 2: %v", err)
		}
		if pr.Number != 55 || pr.HeadRepoID != 999 {
			t.Fatalf("pr = %+v", pr)
		}
	})

	t.Run("tier 3 paginated open pulls fallback", func(t *testing.T) {
		var srvURL string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/repos/octo/repo/commits/" + headSHA + "/pulls":
				w.WriteHeader(http.StatusNotFound)
			case "/repos/octo/repo/pulls":
				if r.URL.Query().Get("page") != "2" {
					w.Header().Set("Link", fmt.Sprintf(`<%s/repos/octo/repo/pulls?state=open&per_page=100&page=2>; rel="next"`, srvURL))
					_ = json.NewEncoder(w).Encode([]map[string]any{})
					return
				}
				_ = json.NewEncoder(w).Encode([]map[string]any{
					{
						"number": 77,
						"state":  "open",
						"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 888}},
						"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
					},
				})
			case "/repos/octo/repo/pulls/77":
				_ = json.NewEncoder(w).Encode(map[string]any{
					"number": 77,
					"state":  "open",
					"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 888}},
					"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
				})
			default:
				t.Fatalf("unexpected path: %s", r.URL.Path)
			}
		}))
		defer srv.Close()
		srvURL = srv.URL

		client := &GitHubClient{APIBase: srv.URL, Token: "tok"}
		pr, err := client.ResolvePullRequest(context.Background(), ResolvePRRequest{
			Owner:      "octo",
			Repo:       "repo",
			HeadSHA:    headSHA,
			HeadRepoID: 888,
			BaseRepoID: 100,
		})
		if err != nil {
			t.Fatalf("ResolvePullRequest tier 3: %v", err)
		}
		if pr.Number != 77 {
			t.Fatalf("pr = %+v", pr)
		}
	})

	t.Run("ambiguous 2 matches fails closed", func(t *testing.T) {
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			t.Fatalf("should not hit GitHub API when tier 1 already has 2 matches")
		}))
		defer srv.Close()

		wrJSON := fmt.Sprintf(`[
			{"number":1,"head":{"sha":%q,"repo":{"id":100}},"base":{"repo":{"id":100}}},
			{"number":2,"head":{"sha":%q,"repo":{"id":100}},"base":{"repo":{"id":100}}}
		]`, headSHA, headSHA)
		client := &GitHubClient{APIBase: srv.URL, Token: "tok"}
		_, err := client.ResolvePullRequest(context.Background(), ResolvePRRequest{
			Owner:              "octo",
			Repo:               "repo",
			HeadSHA:            headSHA,
			HeadRepoID:         100,
			BaseRepoID:         100,
			WorkflowRunPRsJSON: wrJSON,
		})
		if err == nil || !strings.Contains(err.Error(), "found 2") {
			t.Fatalf("expected ambiguity error, got %v", err)
		}
	})
}

func TestCreatePullRequestReview(t *testing.T) {
	sha := strings.Repeat("d", 40)
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"

	t.Run("posts scrubbed review and drops mutated or invalid paths", func(t *testing.T) {
		var gotMethod, gotPath, gotAuth string
		var gotReq PullRequestReviewRequest

		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			gotMethod = r.Method
			gotPath = r.URL.Path
			gotAuth = r.Header.Get("Authorization")
			if err := json.NewDecoder(r.Body).Decode(&gotReq); err != nil {
				t.Fatalf("decode body: %v", err)
			}
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":707}`))
		}))
		defer srv.Close()

		client := &GitHubClient{APIBase: srv.URL, Token: "ghs_review"}
		resp, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
			CommitID: sha,
			Body:     "Summary with secret " + ghpTok,
			Comments: []PullRequestReviewComment{
				{
					Path: "pkg/handler.go",
					Line: 18,
					Body: "Leaked token " + awsKey + " in inline comment",
				},
				{
					Path: "pkg/" + awsKey + "/secret.go",
					Line: 5,
					Body: "Must be dropped because path mutates under redaction",
				},
				{
					Path: "../escape.go",
					Line: 10,
					Body: "Must be dropped because path fails CheckRepoPath",
				},
			},
		})
		if err != nil {
			t.Fatalf("CreatePullRequestReview: %v", err)
		}
		if resp == nil || resp.ID != 707 {
			t.Fatalf("resp = %+v, want ID=707", resp)
		}
		if gotMethod != http.MethodPost || gotPath != "/repos/octo/repo/pulls/42/reviews" {
			t.Fatalf("request = %s %s", gotMethod, gotPath)
		}
		if gotAuth != "Bearer ghs_review" {
			t.Fatalf("auth = %q", gotAuth)
		}
		if gotReq.CommitID != sha || gotReq.Event != "COMMENT" {
			t.Fatalf("commit_id=%q event=%q", gotReq.CommitID, gotReq.Event)
		}
		if strings.Contains(gotReq.Body, ghpTok) {
			t.Fatalf("review body leaked secret: %q", gotReq.Body)
		}
		if len(gotReq.Comments) != 1 {
			t.Fatalf("expected 1 surviving comment, got %+v", gotReq.Comments)
		}
		if gotReq.Comments[0].Path != "pkg/handler.go" || gotReq.Comments[0].Line != 18 || gotReq.Comments[0].Side != "RIGHT" {
			t.Fatalf("unexpected comment: %+v", gotReq.Comments[0])
		}
		if strings.Contains(gotReq.Comments[0].Body, awsKey) {
			t.Fatalf("inline comment body leaked secret: %q", gotReq.Comments[0].Body)
		}
	})

	t.Run("rejects invalid commit_id and fails closed on scrubber error", func(t *testing.T) {
		called := false
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			called = true
			w.WriteHeader(http.StatusOK)
		}))
		defer srv.Close()

		client := &GitHubClient{APIBase: srv.URL, Token: "ghs_review"}
		if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
			CommitID: "not-a-40-hex-sha",
			Body:     "summary",
		}); err == nil {
			t.Fatal("expected error for invalid commit_id")
		}

		failClient := &GitHubClient{
			APIBase:  srv.URL,
			Token:    "ghs_review",
			Scrubber: &redact.Scrubber{RequireBinary: true},
		}
		if _, err := failClient.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
			CommitID: sha,
			Body:     "summary",
			Comments: []PullRequestReviewComment{{Path: "pkg/a.go", Line: 1, Body: "note"}},
		}); err == nil {
			t.Fatal("expected fail-closed error when scrubber fails")
		}
		if called {
			t.Fatal("HTTP server must not be called on validation or scrubber failure")
		}
	})
}

// Whatever event a caller asks for, GitHub gets a COMMENT or nothing.
func TestCreatePullRequestReviewPostsOnlyComments(t *testing.T) {
	var events []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var got PullRequestReviewRequest
		if err := json.NewDecoder(r.Body).Decode(&got); err != nil {
			t.Errorf("decode body: %v", err)
		}
		events = append(events, got.Event)
		_, _ = w.Write([]byte(`{"id":1}`))
	}))
	defer srv.Close()
	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_review"}
	for _, tc := range []struct {
		event string
		want  []string
	}{
		{"", []string{"COMMENT"}},
		{"COMMENT", []string{"COMMENT"}},
		{"REQUEST_CHANGES", []string{"COMMENT"}},
		{"APPROVE", nil},
		{"approve", nil},
	} {
		events = nil
		_, err := client.CreatePullRequestReview(t.Context(), "octo", "repo", 42, PullRequestReviewRequest{
			CommitID: strings.Repeat("d", 40), Body: "summary", Event: tc.event,
		})
		if (err != nil) != (tc.want == nil) || !reflect.DeepEqual(events, tc.want) {
			t.Errorf("event %q: posted %q (%v), want %q", tc.event, events, err, tc.want)
		}
	}
}

// postedReviewBody posts body through GitHubClient and returns what GitHub got.
func postedReviewBody(t *testing.T, body string) string {
	t.Helper()
	var got PullRequestReviewRequest
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if err := json.NewDecoder(r.Body).Decode(&got); err != nil {
			t.Errorf("decode body: %v", err)
		}
		_, _ = w.Write([]byte(`{"id":1}`))
	}))
	defer srv.Close()
	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_review"}
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: strings.Repeat("d", 40), Body: body,
	}); err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	return got.Body
}

// TestPullRequestReviewBodyIsClampedAfterScrubbing puts a token across the cut:
// clamping first would leave a fragment that no redaction rule matches. The two
// paddings make sure one cut falls inside a two-byte rune.
func TestPullRequestReviewBodyIsClampedAfterScrubbing(t *testing.T) {
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	for _, pad := range []int{MaxPullRequestReviewBodyBytes - 25, MaxPullRequestReviewBodyBytes - 26} {
		body := strings.Repeat("a", pad) + " " + ghpTok + " " + strings.Repeat("\u00e9", 5000)
		straddling := postedReviewBody(t, body)
		if strings.Contains(straddling, "ghp_") {
			t.Errorf("pad %d: a token fragment survived the cut: %q", pad, straddling[len(straddling)-60:])
		}

		body = strings.Repeat("a", pad-100) + strings.Repeat("\u00e9", 5000)
		for name, got := range map[string]string{"token": straddling, "runes": postedReviewBody(t, body)} {
			if len(got) > MaxPullRequestReviewBodyBytes || len(got) < MaxPullRequestReviewBodyBytes-1 {
				t.Errorf("pad %d, %s: %d bytes, want the %d-byte cap filled", pad, name, len(got), MaxPullRequestReviewBodyBytes)
			}
			if !utf8.ValidString(got) || !strings.HasSuffix(got, "_(truncated)_") {
				t.Errorf("pad %d, %s: bad ending %q", pad, name, got[len(got)-30:])
			}
		}
	}

	exact := strings.Repeat("a", MaxPullRequestReviewBodyBytes)
	if got := postedReviewBody(t, exact); got != exact {
		t.Errorf("a body of exactly the cap was changed to %d bytes", len(got))
	}
}

func TestCreateCommitStatusEgressScrubbing(t *testing.T) {
	sha := strings.Repeat("a", 40)
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"

	t.Run("scrubs secrets before clamping description", func(t *testing.T) {
		var gotDesc string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			var payload struct {
				Description string `json:"description"`
			}
			if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
				t.Fatalf("decode body: %v", err)
			}
			gotDesc = payload.Description
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":1}`))
		}))
		defer srv.Close()

		client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}

		// Plain secret in description.
		if err := client.CreateCommitStatus(context.Background(), "octo", "repo", sha, "failure", "blocked: "+awsKey); err != nil {
			t.Fatalf("CreateCommitStatus: %v", err)
		}
		if strings.Contains(gotDesc, awsKey) {
			t.Fatalf("commit status description leaked secret: %q", gotDesc)
		}

		// Secret straddling the 140-rune MaxStatusDescription boundary must be
		// scrubbed before clamping so no partial token survives.
		straddling := strings.Repeat("a", MaxStatusDescription-10) + " " + ghpTok
		if err := client.CreateCommitStatus(context.Background(), "octo", "repo", sha, "failure", straddling); err != nil {
			t.Fatalf("CreateCommitStatus straddling: %v", err)
		}
		if strings.Contains(gotDesc, "ghp_") {
			t.Fatalf("commit status description leaked partial secret across clamp boundary: %q", gotDesc)
		}
		if len([]rune(gotDesc)) > MaxStatusDescription {
			t.Fatalf("description not clamped: len=%d", len([]rune(gotDesc)))
		}
	})

	t.Run("posts a fixed error and none of the text when the scrubber fails", func(t *testing.T) {
		var posted []map[string]string
		answer := http.StatusCreated
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			var payload map[string]string
			if err := json.NewDecoder(r.Body).Decode(&payload); err != nil {
				t.Errorf("decode body: %v", err)
			}
			posted = append(posted, payload)
			w.WriteHeader(answer)
		}))
		defer srv.Close()

		client := &GitHubClient{
			APIBase:  srv.URL,
			Token:    "ghs_test",
			Scrubber: &redact.Scrubber{RequireBinary: true},
		}
		want := map[string]string{"state": "error", "context": StatusContext, "description": withheldStatusDescription}
		for _, state := range []string{"success", "failure", "error"} {
			posted = nil
			err := client.CreateCommitStatus(context.Background(), "octo", "repo", sha, state, "blocked near "+awsKey)
			if len(posted) != 1 || !maps.Equal(posted[0], want) {
				t.Errorf("%s: posted %v, want one %v", state, posted, want)
			}
			// The commit says something other than what was asked for, unless that
			// was `error`.
			if (err == nil) != (state == "error") {
				t.Errorf("%s: err = %v", state, err)
			}
			if err != nil && strings.Contains(err.Error(), awsKey) {
				t.Errorf("%s: the error repeats the description: %v", state, err)
			}
		}

		answer = http.StatusForbidden
		if err := client.CreateCommitStatus(context.Background(), "octo", "repo", sha, "error", "x"); err == nil {
			t.Error("no error although the fixed status was refused")
		}
	})

	t.Run("a pending status needs no scrubber", func(t *testing.T) {
		var got map[string]string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			_ = json.NewDecoder(r.Body).Decode(&got)
			w.WriteHeader(http.StatusCreated)
		}))
		defer srv.Close()
		client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test", Scrubber: &redact.Scrubber{RequireBinary: true}}
		if err := client.CreatePendingStatus(context.Background(), "octo", "repo", sha, ""); err != nil {
			t.Fatal(err)
		}
		if got["state"] != "pending" || got["description"] != pendingStatusDescription {
			t.Errorf("posted %v", got)
		}
	})
}

// GitHub counts the text it decodes, in which each invalid byte has become a
// character of three bytes.
func TestCommentIsCutBetweenCharacters(t *testing.T) {
	var sent string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var payload struct {
			Body string `json:"body"`
		}
		_ = json.NewDecoder(r.Body).Decode(&payload)
		sent = payload.Body
	}))
	defer srv.Close()
	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}
	for i := range 4 {
		if err := client.EditComment(t.Context(), "octo", "repo", 9, strings.Repeat("x", i)+strings.Repeat("😀", MaxCommentBytes/4+1)); err != nil {
			t.Fatal(err)
		}
		if len(sent) > MaxCommentBytes || len(sent) < MaxCommentBytes-100 || strings.ContainsRune(sent, utf8.RuneError) {
			t.Errorf("%d before: %d bytes, a character was cut = %v", i, len(sent), strings.ContainsRune(sent, utf8.RuneError))
		}
	}
	if err := client.EditComment(t.Context(), "octo", "repo", 9, strings.Repeat("a\xff", MaxCommentBytes/3)); err != nil {
		t.Fatal(err)
	}
	if len(sent) > MaxCommentBytes || !strings.Contains(sent, "Report truncated") {
		t.Errorf("invalid bytes: %d bytes sent", len(sent))
	}
}

// A cancelled job must not leave the commit with an older success because
// redaction was what the cancellation interrupted.
func TestFixedErrorStatusOutlivesCancelledRedaction(t *testing.T) {
	testsupport.RequireShellFakes(t)
	bin := filepath.Join(t.TempDir(), "dcredact")
	if err := os.WriteFile(bin, []byte("#!/bin/sh\n: > \"$0.started\"\nexec sleep 30\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	var posted []map[string]string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		var payload map[string]string
		_ = json.NewDecoder(r.Body).Decode(&payload)
		posted = append(posted, payload)
		w.WriteHeader(http.StatusCreated)
	}))
	defer srv.Close()

	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()
	go func() {
		for ctx.Err() == nil {
			if _, err := os.Stat(bin + ".started"); err == nil {
				cancel()
			}
			time.Sleep(5 * time.Millisecond)
		}
	}()
	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test", Scrubber: &redact.Scrubber{Client: redact.New(bin), RequireBinary: true}}
	if err := client.CreateCommitStatus(ctx, "octo", "repo", strings.Repeat("a", 40), "success", "passed"); err == nil {
		t.Error("no error although success was not posted")
	}
	if len(posted) != 1 || posted[0]["state"] != "error" || posted[0]["description"] != withheldStatusDescription {
		t.Errorf("posted %v, want the fixed error", posted)
	}
}

// A later run reads the result marker to see whose the comment is, so a report
// that is cut to size must keep it.
func TestCommentCutToSizeKeepsResultMarker(t *testing.T) {
	head := strings.Repeat("a", 40)
	want := ResultMarker{HeadSHA: head, RunID: "18446744073709551615"}
	const line = "- one finding\n"
	report := StickyMarker + "\n" + strings.Repeat(line, (MaxCommentBytes-len(StickyMarker)-2)/len(line))
	report += strings.Repeat("x", MaxCommentBytes-len(report)-1) + "\n"
	if len(report) != MaxCommentBytes {
		t.Fatalf("report is %d bytes", len(report))
	}

	var sent string
	var existing []map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Method == http.MethodGet {
			_ = json.NewEncoder(w).Encode(existing)
			return
		}
		var payload struct {
			Body string `json:"body"`
		}
		_ = json.NewDecoder(r.Body).Decode(&payload)
		sent = payload.Body
		_, _ = w.Write([]byte(`{"id":9}`))
	}))
	defer srv.Close()
	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}
	upsert := func(body string) error {
		_, _, err := client.UpsertStickyComment(t.Context(), "octo", "repo", 1, body)
		return err
	}
	for _, tc := range []struct {
		name  string
		found bool
		send  func(string) error
	}{
		{"create", false, upsert},
		{"update", true, upsert},
		{"edit", false, func(body string) error { return client.EditComment(t.Context(), "octo", "repo", 9, body) }},
	} {
		for size, body := range map[string]string{"at the cap": report, "over the cap": report + strings.Repeat(line, 5000)} {
			sent, existing = "", []map[string]any{}
			if tc.found {
				existing = append(existing, map[string]any{
					"id": 9, "body": StickyMarker, "user": map[string]string{"type": "Bot", "login": DefaultStickyBotLogin},
				})
			}
			if err := tc.send(AppendResultMarker(body, want.HeadSHA, want.RunID)); err != nil {
				t.Fatalf("%s %s: %v", tc.name, size, err)
			}
			if got, ok := ParseResultMarker(sent); !ok || got != want {
				t.Errorf("%s %s: marker = %v %v; the comment ends %q", tc.name, size, got, ok, sent[max(len(sent)-120, 0):])
			}
			if len(sent) > MaxCommentBytes || !strings.HasPrefix(sent, StickyMarker+"\n") || strings.Count(sent, "Report truncated") != 1 {
				t.Errorf("%s %s: %d bytes, starts %q, %d notes that it was cut", tc.name, size, len(sent), sent[:min(len(sent), 40)], strings.Count(sent, "Report truncated"))
			}
		}
	}
	// Nothing is cut, and the marker stays, when both fit.
	small := AppendResultMarker(StickyMarker+"\nfine\n", want.HeadSHA, want.RunID)
	if got := enforceCommentCap(small); got != small {
		t.Errorf("a small comment was changed to %q", got)
	}
}

func TestUpsertStickyCommentAndEditCommentEgressScrubbing(t *testing.T) {
	ghpTok := "ghp_" + "1234567890abcdefghij1234567890abcdef"
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"

	t.Run("scrubs secrets on both create and update paths", func(t *testing.T) {
		var postedBody, patchedBody string
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch {
			case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/issues/42/comments":
				_ = json.NewEncoder(w).Encode([]map[string]any{
					{
						"id":   202,
						"body": StickyMarker + "\nexisting",
						"user": map[string]string{"type": "Bot", "login": DefaultStickyBotLogin},
					},
				})
				return
			case r.Method == http.MethodPatch && r.URL.Path == "/repos/octo/repo/issues/comments/202":
				var payload struct {
					Body string `json:"body"`
				}
				_ = json.NewDecoder(r.Body).Decode(&payload)
				patchedBody = payload.Body
				w.WriteHeader(http.StatusOK)
				_, _ = w.Write([]byte(`{"id":202}`))
				return
			case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/issues/43/comments":
				_ = json.NewEncoder(w).Encode([]map[string]any{})
				return
			case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/issues/43/comments":
				var payload struct {
					Body string `json:"body"`
				}
				_ = json.NewDecoder(r.Body).Decode(&payload)
				postedBody = payload.Body
				w.WriteHeader(http.StatusCreated)
				_, _ = w.Write([]byte(`{"id":303}`))
				return
			}
			t.Fatalf("unexpected request: %s %s", r.Method, r.URL.String())
		}))
		defer srv.Close()

		client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}

		if _, _, err := client.UpsertStickyComment(context.Background(), "octo", "repo", 42, StickyMarker+"\nsecret "+awsKey); err != nil {
			t.Fatalf("UpsertStickyComment update: %v", err)
		}
		if strings.Contains(patchedBody, awsKey) {
			t.Fatalf("updated sticky comment leaked secret: %q", patchedBody)
		}
		if !strings.HasPrefix(patchedBody, StickyMarker+"\n") {
			t.Fatalf("updated sticky comment lost marker: %q", patchedBody)
		}

		if _, _, err := client.UpsertStickyComment(context.Background(), "octo", "repo", 43, StickyMarker+"\nsecret "+ghpTok); err != nil {
			t.Fatalf("UpsertStickyComment create: %v", err)
		}
		if strings.Contains(postedBody, ghpTok) {
			t.Fatalf("created sticky comment leaked secret: %q", postedBody)
		}
		if !strings.HasPrefix(postedBody, StickyMarker+"\n") {
			t.Fatalf("created sticky comment lost marker: %q", postedBody)
		}

		if err := client.EditComment(context.Background(), "octo", "repo", 202, "edited "+ghpTok); err != nil {
			t.Fatalf("EditComment: %v", err)
		}
		if strings.Contains(patchedBody, ghpTok) {
			t.Fatalf("EditComment leaked secret: %q", patchedBody)
		}
	})

	t.Run("fails closed on missing sticky marker or scrubber error with zero HTTP calls", func(t *testing.T) {
		called := false
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			called = true
			w.WriteHeader(http.StatusOK)
		}))
		defer srv.Close()

		client := &GitHubClient{APIBase: srv.URL, Token: "ghs_test"}
		if _, _, err := client.UpsertStickyComment(context.Background(), "octo", "repo", 42, "missing sticky marker"); err == nil {
			t.Fatal("expected error when sticky marker is missing")
		}

		failClient := &GitHubClient{
			APIBase:  srv.URL,
			Token:    "ghs_test",
			Scrubber: &redact.Scrubber{RequireBinary: true},
		}
		if _, _, err := failClient.UpsertStickyComment(context.Background(), "octo", "repo", 42, StickyMarker+"\nok"); err == nil {
			t.Fatal("expected fail-closed error when UpsertStickyComment scrubber fails")
		}
		if err := failClient.EditComment(context.Background(), "octo", "repo", 202, "ok"); err == nil {
			t.Fatal("expected fail-closed error when EditComment scrubber fails")
		}
		if called {
			t.Fatal("HTTP server must not be called on marker validation or scrubber failure")
		}
	})
}
