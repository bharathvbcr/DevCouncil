package prgateapp

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestHTTPGitHubClientCommitStatusPRAndComments(t *testing.T) {
	const (
		token = "ghs_test_token_123"
		sha   = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	)

	var (
		gotStatusBody map[string]string
		gotCreateBody map[string]string
		gotUpdateBody map[string]string
		commentPages  atomic.Int32
	)

	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.Header.Get("Authorization") != "Bearer "+token {
			http.Error(w, "unauthorized", http.StatusUnauthorized)
			return
		}
		if r.Header.Get("Accept") != "application/vnd.github+json" {
			http.Error(w, "bad accept", http.StatusBadRequest)
			return
		}
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/demo/statuses/"+sha:
			if err := json.NewDecoder(r.Body).Decode(&gotStatusBody); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":1}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/demo/pulls/42":
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"number":42,"state":"open","head":{"sha":"` + sha + `","repo":{"id":9001}},"base":{"sha":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","repo":{"id":1001}}}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/demo/issues/42/comments":
			page := r.URL.Query().Get("page")
			commentPages.Add(1)
			w.Header().Set("Content-Type", "application/json")
			if page == "1" {
				batch := make([]IssueComment, 100)
				for i := range batch {
					batch[i].ID = int64(i + 1)
					batch[i].User.Login = "someone"
					batch[i].User.Type = "User"
					batch[i].Body = fmt.Sprintf("comment %d", i+1)
				}
				_ = json.NewEncoder(w).Encode(batch)
				return
			}
			if page == "2" {
				var c IssueComment
				c.ID = 101
				c.User.Login = "github-actions[bot]"
				c.User.Type = "Bot"
				c.Body = prgate.StickyMarker + "\nhello"
				_ = json.NewEncoder(w).Encode([]IssueComment{c})
				return
			}
			_, _ = w.Write([]byte(`[]`))

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/demo/issues/42/comments":
			if err := json.NewDecoder(r.Body).Decode(&gotCreateBody); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":555,"body":"created"}`))

		case r.Method == http.MethodPatch && r.URL.Path == "/repos/acme/demo/issues/comments/101":
			if err := json.NewDecoder(r.Body).Decode(&gotUpdateBody); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":101,"body":"updated"}`))

		default:
			http.NotFound(w, r)
		}
	}))
	defer srv.Close()

	client := &HTTPGitHubClient{
		APIBase:    srv.URL,
		HTTPClient: srv.Client(),
	}
	ctx := context.Background()

	// PostCommitStatus truncates description > 140 bytes and uses prgate.StatusContext.
	longDesc := strings.Repeat("a", 160)
	if err := client.PostCommitStatus(ctx, token, "acme", "demo", sha, prgate.OutcomeSuccess, longDesc); err != nil {
		t.Fatalf("PostCommitStatus: %v", err)
	}
	if gotStatusBody["context"] != prgate.StatusContext {
		t.Fatalf("context = %q, want %q", gotStatusBody["context"], prgate.StatusContext)
	}
	if gotStatusBody["state"] != prgate.OutcomeSuccess {
		t.Fatalf("state = %q, want %q", gotStatusBody["state"], prgate.OutcomeSuccess)
	}
	if len(gotStatusBody["description"]) != prgate.MaxStatusDescription {
		t.Fatalf("description len = %d, want %d", len(gotStatusBody["description"]), prgate.MaxStatusDescription)
	}

	// Reject invalid SHA and invalid state without hitting network.
	if err := client.PostCommitStatus(ctx, token, "acme", "demo", "not-a-sha", prgate.OutcomeSuccess, "ok"); err == nil {
		t.Fatal("expected error for invalid SHA")
	}
	if err := client.PostCommitStatus(ctx, token, "acme", "demo", sha, "neutral", "ok"); err == nil {
		t.Fatal("expected error for invalid status state")
	}

	// GetPullRequest.
	pr, err := client.GetPullRequest(ctx, token, "acme", "demo", 42)
	if err != nil {
		t.Fatalf("GetPullRequest: %v", err)
	}
	if pr.Number != 42 || pr.Head.SHA != sha || pr.Head.Repo.ID != 9001 || pr.Base.Repo.ID != 1001 {
		t.Fatalf("unexpected PR info: %+v", pr)
	}

	// ListIssueComments paginates across 2 pages.
	comments, err := client.ListIssueComments(ctx, token, "acme", "demo", 42)
	if err != nil {
		t.Fatalf("ListIssueComments: %v", err)
	}
	if len(comments) != 101 || commentPages.Load() != 2 {
		t.Fatalf("comments len=%d pages=%d, want 101 / 2", len(comments), commentPages.Load())
	}
	if comments[100].ID != 101 || comments[100].User.Login != "github-actions[bot]" {
		t.Fatalf("unexpected last comment: %+v", comments[100])
	}

	// CreateIssueComment & UpdateIssueComment.
	created, err := client.CreateIssueComment(ctx, token, "acme", "demo", 42, prgate.StickyMarker+"\nnew")
	if err != nil {
		t.Fatalf("CreateIssueComment: %v", err)
	}
	if created.ID != 555 || gotCreateBody["body"] != prgate.StickyMarker+"\nnew" {
		t.Fatalf("unexpected create result: %+v body=%v", created, gotCreateBody)
	}
	updated, err := client.UpdateIssueComment(ctx, token, "acme", "demo", 101, prgate.StickyMarker+"\nupd")
	if err != nil {
		t.Fatalf("UpdateIssueComment: %v", err)
	}
	if updated.ID != 101 || gotUpdateBody["body"] != prgate.StickyMarker+"\nupd" {
		t.Fatalf("unexpected update result: %+v body=%v", updated, gotUpdateBody)
	}
}

func TestAuthorizeActionsOIDC(t *testing.T) {
	t.Run("success", func(t *testing.T) {
		var gotAudience, gotOIDCAuth, gotPostedToken string
		srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/oidc":
				gotAudience = r.URL.Query().Get("audience")
				gotOIDCAuth = r.Header.Get("Authorization")
				w.Header().Set("Content-Type", "application/json")
				_, _ = w.Write([]byte(`{"value":"eyJ.test.jwt"}`))
			case ActionsOIDCPath:
				var body struct {
					OIDCToken string `json:"oidc_token"`
				}
				if err := json.NewDecoder(r.Body).Decode(&body); err != nil {
					http.Error(w, err.Error(), http.StatusBadRequest)
					return
				}
				gotPostedToken = body.OIDCToken
				w.Header().Set("Content-Type", "application/json")
				_, _ = w.Write([]byte(`{"allowed":true}`))
			default:
				http.NotFound(w, r)
			}
		}))
		defer srv.Close()

		err := AuthorizeActionsOIDC(context.Background(), ActionsOIDCConfig{
			RelayURL:         srv.URL + "/",
			Audience:         "https://relay.example.com",
			OIDCRequestURL:   srv.URL + "/oidc?foo=1",
			OIDCRequestToken: "req-token-abc",
			HTTPClient:       srv.Client(),
		})
		if err != nil {
			t.Fatalf("AuthorizeActionsOIDC failed: %v", err)
		}
		if gotAudience != "https://relay.example.com" {
			t.Fatalf("audience = %q, want https://relay.example.com", gotAudience)
		}
		if gotOIDCAuth != "bearer req-token-abc" {
			t.Fatalf("OIDC auth header = %q", gotOIDCAuth)
		}
		if gotPostedToken != "eyJ.test.jwt" {
			t.Fatalf("posted oidc_token = %q", gotPostedToken)
		}
	})

	t.Run("relay_403_sanitizes_error", func(t *testing.T) {
		srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/oidc" {
				_, _ = w.Write([]byte(`{"value":"eyJ.test.jwt"}`))
				return
			}
			w.WriteHeader(http.StatusForbidden)
			_, _ = w.Write([]byte(`{"error":"tier_required\r\n::set-output%evil"}`))
		}))
		defer srv.Close()

		err := AuthorizeActionsOIDC(context.Background(), ActionsOIDCConfig{
			RelayURL:         srv.URL,
			OIDCRequestURL:   srv.URL + "/oidc",
			OIDCRequestToken: "req-token",
			HTTPClient:       srv.Client(),
		})
		if err == nil {
			t.Fatal("expected error on HTTP 403")
		}
		msg := err.Error()
		if !strings.Contains(msg, "HTTP 403") || strings.Contains(msg, "\n") || strings.Contains(msg, "::") || strings.Contains(msg, "%") {
			t.Fatalf("unsanitized error: %q", msg)
		}
	})

	t.Run("relay_200_allowed_false_or_non_bool", func(t *testing.T) {
		for _, body := range []string{`{"allowed":false}`, `{"allowed":"true"}`, `{}`} {
			srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				if r.URL.Path == "/oidc" {
					_, _ = w.Write([]byte(`{"value":"eyJ.test.jwt"}`))
					return
				}
				_, _ = w.Write([]byte(body))
			}))
			err := AuthorizeActionsOIDC(context.Background(), ActionsOIDCConfig{
				RelayURL:         srv.URL,
				OIDCRequestURL:   srv.URL + "/oidc",
				OIDCRequestToken: "req-token",
				HTTPClient:       srv.Client(),
			})
			srv.Close()
			if err == nil {
				t.Fatalf("expected failure for body %s", body)
			}
		}
	})

	t.Run("rejects_non_https_and_malformed_token", func(t *testing.T) {
		if err := AuthorizeActionsOIDC(context.Background(), ActionsOIDCConfig{
			RelayURL:         "http://relay.example.com",
			OIDCRequestURL:   "https://oidc.example.com",
			OIDCRequestToken: "tok",
		}); err == nil {
			t.Fatal("expected error for http:// relay URL")
		}
		if err := AuthorizeActionsOIDC(context.Background(), ActionsOIDCConfig{
			RelayURL:         "https://relay.example.com",
			OIDCRequestURL:   "https://oidc.example.com",
			OIDCRequestToken: "bad\ntoken",
		}); err == nil {
			t.Fatal("expected error for newline in OIDC token")
		}
	})
}
