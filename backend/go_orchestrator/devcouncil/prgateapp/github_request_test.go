package prgateapp

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"
)

// scriptedGitHub answers each request with the next scripted status, then 200.
type scriptedGitHub struct {
	mu       sync.Mutex
	statuses []int
	header   http.Header
	body     string
	bodies   []string // request bodies seen
}

func (g *scriptedGitHub) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	raw, _ := io.ReadAll(r.Body)
	g.mu.Lock()
	defer g.mu.Unlock()
	g.bodies = append(g.bodies, string(raw))
	status := http.StatusOK
	if len(g.statuses) > 0 {
		status, g.statuses = g.statuses[0], g.statuses[1:]
	}
	if status != http.StatusOK {
		for k, v := range g.header {
			w.Header()[k] = v
		}
		w.WriteHeader(status)
		_, _ = io.WriteString(w, `{"message":"upstream said no to ghs_secret_token"}`)
		return
	}
	_, _ = io.WriteString(w, g.body)
}

func testAppKey(t *testing.T) *rsa.PrivateKey {
	t.Helper()
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	return key
}

func TestHTTPGitHubClientRetriesByMethod(t *testing.T) {
	key := testAppKey(t)
	type call func(ctx context.Context, c *HTTPGitHubClient) error
	create := func(ctx context.Context, c *HTTPGitHubClient) error {
		_, err := c.CreateCheckRun(ctx, "ghs_secret_token", "acme", "widget", CheckRunRequest{Name: CheckRunName, Status: "in_progress"})
		return err
	}
	update := func(status string) call {
		return func(ctx context.Context, c *HTTPGitHubClient) error {
			_, err := c.UpdateCheckRun(ctx, "ghs_secret_token", "acme", "widget", 7, CheckRunRequest{Name: CheckRunName, Status: status})
			return err
		}
	}
	review := func(ctx context.Context, c *HTTPGitHubClient) error {
		_, err := c.CreatePullRequestReview(ctx, "ghs_secret_token", "acme", "widget", 42, PullRequestReviewRequest{CommitID: testHeadSHA, Body: "b"})
		return err
	}
	const (
		badGateway = http.StatusBadGateway
		tooMany    = http.StatusTooManyRequests
	)
	for _, tc := range []struct {
		name     string
		call     call
		statuses []int
		header   http.Header
		calls    int
		wantErr  string
	}{
		{"token is minted again", func(ctx context.Context, c *HTTPGitHubClient) error {
			_, err := c.CreateInstallationToken(ctx, 777, "widget")
			return err
		}, []int{badGateway, badGateway}, nil, 3, ""},
		{"result is sent again", update("completed"), []int{badGateway}, nil, 2, ""},
		{"result gives up after three", update("completed"), []int{badGateway, badGateway, badGateway}, nil, 3, "github PATCH check run failed (HTTP 502)"},
		{"progress is sent once", update("in_progress"), []int{badGateway}, nil, 1, "HTTP 502"},
		{"progress is sent once even when rate limited", update("in_progress"), []int{tooMany}, nil, 1, "HTTP 429"},
		{"a check is not created twice", create, []int{badGateway}, nil, 1, "HTTP 502"},
		{"a refused check is created later", create, []int{tooMany}, http.Header{"Retry-After": {"1"}}, 2, ""},
		{"a review is not posted twice", review, []int{badGateway}, nil, 1, "HTTP 502"},
		{"a missing permission is not retried", update("completed"), []int{http.StatusForbidden}, nil, 1, "HTTP 403"},
		{"queries are read again", func(ctx context.Context, c *HTTPGitHubClient) error {
			return c.DoGraphQL(ctx, "ghs_secret_token", "query{}", nil, nil)
		}, []int{badGateway}, nil, 2, ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gh := &scriptedGitHub{statuses: tc.statuses, header: tc.header, body: `{"id":9,"token":"ghs_new"}`}
			ts := httptest.NewServer(gh)
			defer ts.Close()
			c := &HTTPGitHubClient{
				AppID: "123", PrivateKey: key, APIBase: ts.URL, HTTPClient: ts.Client(),
				Sleep: func(context.Context, time.Duration) error { return nil },
			}
			err := tc.call(context.Background(), c)
			if tc.wantErr == "" && err != nil {
				t.Fatalf("unexpected error: %v", err)
			}
			if tc.wantErr != "" {
				if err == nil || !strings.Contains(err.Error(), tc.wantErr) || !strings.Contains(err.Error(), "upstream said no") {
					t.Fatalf("err = %v, want %q with GitHub's message", err, tc.wantErr)
				}
				if strings.Contains(err.Error(), "ghs_secret_token") {
					t.Fatalf("error carries the token: %v", err)
				}
			}
			if len(gh.bodies) != tc.calls {
				t.Fatalf("%d calls, want %d", len(gh.bodies), tc.calls)
			}
			for _, b := range gh.bodies {
				if b != gh.bodies[0] || b == "" {
					t.Fatalf("a retry sent a different body: %q", gh.bodies)
				}
			}
		})
	}
}

func TestHTTPGitHubClientReadsHeadAndOwnComments(t *testing.T) {
	appCalls := 0
	head := testHeadSHA
	ts := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch r.URL.Path {
		case "/app":
			appCalls++
			_, _ = io.WriteString(w, `{"slug":"devcouncil-gate"}`)
		case "/repos/acme/widget/pulls/42":
			_ = json.NewEncoder(w).Encode(map[string]any{"number": 42, "head": map[string]any{"sha": head}})
		case "/repos/acme/widget/pulls/42/comments":
			_, _ = io.WriteString(w, `[
				{"id":1,"path":"a.go","line":3,"body":"ours","user":{"login":"devcouncil-gate[bot]","type":"Bot"}},
				{"id":2,"path":"a.go","line":3,"body":"another bot","user":{"login":"github-actions[bot]","type":"Bot"}},
				{"id":3,"path":"a.go","line":3,"body":"a look-alike","user":{"login":"devcouncil-gate[bot]","type":"User"}}]`)
		default:
			w.WriteHeader(http.StatusNotFound)
		}
	}))
	defer ts.Close()
	inner := &HTTPGitHubClient{AppID: "123", PrivateKey: testAppKey(t), APIBase: ts.URL, HTTPClient: ts.Client()}
	// The server only ever sees the scrubbing wrapper.
	c := &ScrubbingGitHubClient{Inner: inner}

	for range 2 {
		got, err := c.ListOwnReviewComments(context.Background(), "tok", "acme", "widget", 42)
		if err != nil || len(got) != 1 || got[0].ID != 1 {
			t.Fatalf("comments = %+v err=%v, want only the App's own", got, err)
		}
	}
	if appCalls != 1 {
		t.Fatalf("the App's login was looked up %d times, want once", appCalls)
	}
	if got, err := c.PullRequestHeadSHA(context.Background(), "tok", "acme", "widget", 42); err != nil || got != testHeadSHA {
		t.Fatalf("head = %q err=%v", got, err)
	}
	head = ""
	if got, err := c.PullRequestHeadSHA(context.Background(), "tok", "acme", "widget", 42); err == nil {
		t.Fatalf("a reply without a head commit must be an error, got %q", got)
	}
	if _, err := (&ScrubbingGitHubClient{Inner: &fakeGitHub{}}).PullRequestHeadSHA(context.Background(), "tok", "acme", "widget", 42); err == nil {
		t.Fatal("a client without the lookup must say so")
	}
}

// TestAnnotationsAreSentOnce: GitHub adds the annotations of an update to those the
// check already has, so an update that carries them must not be repeated.
func TestAnnotationsAreSentOnce(t *testing.T) {
	check := CheckRunRequest{Name: ManviReviewCheckRunName, Status: "completed", Conclusion: "failure", Output: CheckRunOutput{
		Summary: "S", Annotations: []CheckRunAnnotation{{Path: "a.go", StartLine: 1, EndLine: 1, AnnotationLevel: "failure", Message: "m"}},
	}}
	const badGateway = http.StatusBadGateway
	for _, tc := range []struct {
		name                      string
		statuses                  []int
		calls, annotated          int
		wantErr, wantNotConfirmed bool
	}{
		{"accepted", nil, 2, 1, false, false},
		{"reply to the result lost", []int{badGateway}, 3, 1, false, false},
		{"reply to the annotations lost", []int{http.StatusOK, badGateway}, 2, 1, true, true},
		{"annotations refused", []int{http.StatusOK, http.StatusUnprocessableEntity}, 2, 1, true, true},
		{"result refused", []int{http.StatusUnprocessableEntity}, 1, 0, true, false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			gh := &scriptedGitHub{statuses: tc.statuses, body: `{"id":9}`}
			ts := httptest.NewServer(gh)
			defer ts.Close()
			c := &HTTPGitHubClient{APIBase: ts.URL, HTTPClient: ts.Client(), Sleep: func(context.Context, time.Duration) error { return nil }}
			resp, err := c.UpdateCheckRun(t.Context(), "tok", "acme", "widget", 7, check)
			if (err != nil) != tc.wantErr || errors.Is(err, errAnnotationsNotConfirmed) != tc.wantNotConfirmed {
				t.Errorf("err = %v", err)
			}
			if (resp == nil) != (tc.wantErr && !tc.wantNotConfirmed) {
				t.Errorf("resp = %+v", resp)
			}
			annotated := 0
			for _, body := range gh.bodies {
				if strings.Contains(body, `"annotations"`) {
					annotated++
				}
				if !strings.Contains(body, `"conclusion":"failure"`) {
					t.Errorf("an update without the conclusion: %s", body)
				}
			}
			if len(gh.bodies) != tc.calls || annotated != tc.annotated {
				t.Errorf("%d calls, %d with annotations; want %d and %d", len(gh.bodies), annotated, tc.calls, tc.annotated)
			}
		})
	}
}

// The HTTP client is the last step before GitHub, so it never sends a review that
// approves or blocks, also when nothing wraps it.
func TestHTTPGitHubClientPostsReviewsAsComment(t *testing.T) {
	for _, event := range []string{"", "COMMENT", "REQUEST_CHANGES", "APPROVE"} {
		var got PullRequestReviewRequest
		srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if err := json.NewDecoder(r.Body).Decode(&got); err != nil {
				t.Errorf("decode body: %v", err)
			}
			_, _ = w.Write([]byte(`{"id":1}`))
		}))
		c := &HTTPGitHubClient{APIBase: srv.URL, HTTPClient: srv.Client()}
		_, err := c.CreatePullRequestReview(t.Context(), "tok", "acme", "widget", 42, PullRequestReviewRequest{
			CommitID: testHeadSHA, Body: "b", Event: event,
		})
		srv.Close()
		if err != nil || got.Event != "COMMENT" {
			t.Errorf("event %q: posted %q (%v), want COMMENT", event, got.Event, err)
		}
	}
}
