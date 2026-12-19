package prgate

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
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
	var gotMethod, gotPath, gotAuth string
	var gotBody PullRequestReviewRequest

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		gotMethod = r.Method
		gotPath = r.URL.Path
		gotAuth = r.Header.Get("Authorization")
		if err := json.NewDecoder(r.Body).Decode(&gotBody); err != nil {
			t.Fatalf("decode review body: %v", err)
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte(`{"id":707,"html_url":"https://github.com/octo/repo/pull/42#pullrequestreview-707"}`))
	}))
	defer srv.Close()

	client := &GitHubClient{APIBase: srv.URL, Token: "ghs_review_tok"}
	resp, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: sha,
		Body:     "Manvi review summary",
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{
			{Path: "pkg/service.go", Line: 18, Body: "Check nil error before dereference."},
		},
	})
	if err != nil {
		t.Fatalf("CreatePullRequestReview: %v", err)
	}
	if resp == nil || resp.ID != 707 {
		t.Fatalf("unexpected response: %+v", resp)
	}
	if gotMethod != http.MethodPost || gotPath != "/repos/octo/repo/pulls/42/reviews" {
		t.Fatalf("request = %s %s", gotMethod, gotPath)
	}
	if gotAuth != "Bearer ghs_review_tok" {
		t.Fatalf("auth = %q", gotAuth)
	}
	if gotBody.CommitID != sha || gotBody.Event != "COMMENT" || len(gotBody.Comments) != 1 || gotBody.Comments[0].Side != "RIGHT" {
		t.Fatalf("unexpected payload: %+v", gotBody)
	}

	// Validation guardrails: invalid SHA, non-positive PR number, invalid event, traversal path.
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: "not-a-sha",
		Event:    "COMMENT",
	}); err == nil {
		t.Fatal("expected error for invalid commit_id")
	}
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 0, PullRequestReviewRequest{
		CommitID: sha,
		Event:    "COMMENT",
	}); err == nil {
		t.Fatal("expected error for non-positive prNumber")
	}
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: sha,
		Event:    "INVALID_EVENT",
	}); err == nil {
		t.Fatal("expected error for invalid review event")
	}
	if _, err := client.CreatePullRequestReview(context.Background(), "octo", "repo", 42, PullRequestReviewRequest{
		CommitID: sha,
		Event:    "COMMENT",
		Comments: []PullRequestReviewComment{{Path: "../escape.go", Line: 5, Body: "bad path"}},
	}); err == nil {
		t.Fatal("expected error for traversal comment path")
	}
}
