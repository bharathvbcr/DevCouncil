package prgate

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

type cannedResponse struct {
	status  int
	headers map[string]string
	body    string
	drop    bool // close the connection without answering
}

// retryHarness serves canned responses in order, then 200s, and records the
// waits the client asked for on a fake clock.
type retryHarness struct {
	client *GitHubClient
	calls  atomic.Int32
	slept  []time.Duration
	clock  time.Time
}

func newRetryHarness(t *testing.T, responses ...cannedResponse) *retryHarness {
	t.Helper()
	h := &retryHarness{clock: time.Unix(1_800_000_000, 0)}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_, _ = io.Copy(io.Discard, r.Body)
		call := int(h.calls.Add(1))
		if call > len(responses) {
			if r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/comments") {
				_, _ = w.Write([]byte(`[]`))
				return
			}
			_, _ = w.Write([]byte(`{"id":1}`))
			return
		}
		resp := responses[call-1]
		if resp.drop {
			conn, _, err := w.(http.Hijacker).Hijack()
			if err == nil {
				_ = conn.Close()
			}
			return
		}
		for k, v := range resp.headers {
			w.Header().Set(k, v)
		}
		w.WriteHeader(resp.status)
		_, _ = w.Write([]byte(resp.body))
	}))
	t.Cleanup(srv.Close)
	h.client = &GitHubClient{
		APIBase: srv.URL,
		Token:   "ghs_test_token",
		// A kept-alive connection would make net/http itself retry a GET.
		HTTPClient: &http.Client{Transport: &http.Transport{DisableKeepAlives: true}},
		Now:        func() time.Time { return h.clock },
		Sleep: func(_ context.Context, d time.Duration) error {
			h.slept = append(h.slept, d)
			h.clock = h.clock.Add(d)
			return nil
		},
	}
	return h
}

// The operations under test, one per retry rule.
var retryOps = map[string]func(context.Context, *GitHubClient) error{
	"GET": func(ctx context.Context, c *GitHubClient) error {
		_, err := c.GetPullRequest(ctx, "o", "r", 1)
		return err
	},
	"PATCH": func(ctx context.Context, c *GitHubClient) error {
		return c.EditComment(ctx, "o", "r", 5, "body")
	},
	"POST status": func(ctx context.Context, c *GitHubClient) error {
		return c.CreateCommitStatus(ctx, "o", "r", strings.Repeat("a", 40), "success", "ok")
	},
	"POST review": func(ctx context.Context, c *GitHubClient) error {
		_, err := c.CreatePullRequestReview(ctx, "o", "r", 1, PullRequestReviewRequest{CommitID: strings.Repeat("a", 40), Body: "x"})
		return err
	},
	"POST comment": func(ctx context.Context, c *GitHubClient) error {
		raw, _, status, err := c.doRequest(ctx, http.MethodPost, c.APIBase+"/repos/o/r/issues/1/comments", issueCommentPayload{Body: "x"})
		if err == nil && status >= 300 {
			err = c.apiError("POST issue comment", status, raw)
		}
		return err
	},
}

func TestGitHubRetryRules(t *testing.T) {
	repeatable := []string{"GET", "PATCH", "POST status"}
	all := append([]string{"POST review", "POST comment"}, repeatable...)
	cases := []struct {
		name    string
		first   cannedResponse
		retried []string
	}{
		{"429", cannedResponse{status: 429}, all},
		{"403 with Retry-After", cannedResponse{status: 403, headers: map[string]string{"Retry-After": "2"}}, all},
		{"403 with no requests left", cannedResponse{status: 403, headers: map[string]string{"X-RateLimit-Remaining": "0"}}, all},
		{"403 secondary limit", cannedResponse{status: 403, body: `{"message":"You have exceeded a secondary rate limit."}`}, all},
		{"403 without permission", cannedResponse{status: 403, body: `{"message":"Resource not accessible by integration"}`, headers: map[string]string{"X-RateLimit-Remaining": "4999"}}, nil},
		{"502", cannedResponse{status: 502}, repeatable},
		{"503", cannedResponse{status: 503}, repeatable},
		{"504", cannedResponse{status: 504}, repeatable},
		{"dropped connection", cannedResponse{drop: true}, repeatable},
		{"500", cannedResponse{status: 500}, nil},
		{"401", cannedResponse{status: 401}, nil},
		{"404", cannedResponse{status: 404}, nil},
		{"422", cannedResponse{status: 422}, nil},
	}
	for _, tc := range cases {
		for op, run := range retryOps {
			h := newRetryHarness(t, tc.first)
			err := run(t.Context(), h.client)
			if want := slices.Contains(tc.retried, op); want != (h.calls.Load() == 2) || want != (err == nil) {
				t.Errorf("%s on %s: %d calls, err = %v; want retry = %v", tc.name, op, h.calls.Load(), err, want)
			}

			h = newRetryHarness(t, tc.first)
			h.client.DisableRetry = true
			if err := run(t.Context(), h.client); err == nil || h.calls.Load() != 1 {
				t.Errorf("%s on %s with retry off: %d calls, err = %v", tc.name, op, h.calls.Load(), err)
			}
		}
	}
}

func TestGitHubRetryWaits(t *testing.T) {
	at := func(d time.Duration) string {
		return strconv.FormatInt(time.Unix(1_800_000_000, 0).Add(d).Unix(), 10)
	}
	limited := func(headers map[string]string) cannedResponse { return cannedResponse{status: 429, headers: headers} }
	cases := []struct {
		name      string
		responses []cannedResponse
		want      []time.Duration
		wantCalls int
	}{
		{"backs off and stops after three tries", []cannedResponse{{status: 502}, {status: 502}, {status: 502}, {status: 502}},
			[]time.Duration{time.Second, 3 * time.Second}, 3},
		{"Retry-After seconds", []cannedResponse{limited(map[string]string{"Retry-After": "7"})}, []time.Duration{7 * time.Second}, 2},
		{"Retry-After date", []cannedResponse{limited(map[string]string{"Retry-After": time.Unix(1_800_000_009, 0).UTC().Format(http.TimeFormat)})},
			[]time.Duration{9 * time.Second}, 2},
		{"Retry-After zero still waits a second", []cannedResponse{limited(map[string]string{"Retry-After": "0"})}, []time.Duration{time.Second}, 2},
		{"rate limit reset", []cannedResponse{limited(map[string]string{"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": at(5 * time.Second)})},
			[]time.Duration{6 * time.Second}, 2},
		{"reset is ignored while requests are left", []cannedResponse{limited(map[string]string{"X-RateLimit-Remaining": "9", "X-RateLimit-Reset": at(time.Hour)})},
			[]time.Duration{time.Second}, 2},
		{"Retry-After past the budget gives up at once", []cannedResponse{limited(map[string]string{"Retry-After": "60"})}, nil, 1},
		{"reset past the budget gives up at once", []cannedResponse{limited(map[string]string{"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": at(time.Hour)})}, nil, 1},
		{"absurd reset gives up at once", []cannedResponse{limited(map[string]string{"X-RateLimit-Remaining": "0", "X-RateLimit-Reset": "9000000000000000"})}, nil, 1},
		{"the budget covers both waits", []cannedResponse{limited(map[string]string{"Retry-After": "15"}), limited(map[string]string{"Retry-After": "15"})},
			[]time.Duration{15 * time.Second}, 2},
		{"garbage headers", []cannedResponse{limited(map[string]string{"Retry-After": "soon", "X-RateLimit-Remaining": "0"})}, []time.Duration{time.Second}, 2},
	}
	for _, tc := range cases {
		h := newRetryHarness(t, tc.responses...)
		err := retryOps["GET"](t.Context(), h.client)
		if !slices.Equal(h.slept, tc.want) || h.calls.Load() != int32(tc.wantCalls) {
			t.Errorf("%s: slept %v over %d calls, want %v over %d", tc.name, h.slept, h.calls.Load(), tc.want, tc.wantCalls)
		}
		if succeeded := tc.wantCalls > len(tc.responses); succeeded != (err == nil) {
			t.Errorf("%s: err = %v", tc.name, err)
		}
	}
}

func TestGitHubRetryStopsWithTheContext(t *testing.T) {
	h := newRetryHarness(t, cannedResponse{status: 503}, cannedResponse{status: 503})
	h.client.Sleep = nil // the real one
	h.client.Now = nil
	ctx, cancel := context.WithTimeout(t.Context(), 30*time.Millisecond)
	defer cancel()
	start := time.Now()
	err := retryOps["GET"](ctx, h.client)
	var apiErr *GitHubAPIError
	if !errors.As(err, &apiErr) || apiErr.Status != 503 || h.calls.Load() != 1 {
		t.Errorf("err = %v after %d calls, want the 503 after one", err, h.calls.Load())
	}
	if took := time.Since(start); took > 900*time.Millisecond {
		t.Errorf("took %s: the wait ignored the context", took)
	}
}

func TestGitHubRetrySkipsLocalErrors(t *testing.T) {
	h := newRetryHarness(t)
	h.client.Token = " "
	if err := retryOps["GET"](t.Context(), h.client); err == nil || len(h.slept) != 0 || h.calls.Load() != 0 {
		t.Errorf("err = %v, slept %v, %d calls", err, h.slept, h.calls.Load())
	}
}

func TestGitHubErrorMessages(t *testing.T) {
	long, _ := json.Marshal(map[string]string{"message": strings.Repeat("é", 5000)})
	for name, tc := range map[string]struct{ body, want string }{
		"message":          {`{"message":"Bad credentials"}`, ": Bad credentials"},
		"string error":     {`{"message":"Unprocessable","errors":["Line could not be resolved"]}`, ": Unprocessable (Line could not be resolved)"},
		"object error":     {`{"message":"Validation Failed","errors":[{"code":"custom"},{"message":"too long"}]}`, ": Validation Failed (too long)"},
		"control and ANSI": {`{"message":"a\r\n::set-output x\u001b[31m\u0000b\u202e"}`, ": a ::set-output x[31mb"},
		"echoed token":     {`{"message":"bad token ghs_test_token here"}`, ": bad token [REDACTED] here"},
		"not JSON":         {`<html>ghs_test_token</html>`, ""},
		"bounded":          {string(long), ": " + strings.Repeat("é", 200) + "…"},
	} {
		h := newRetryHarness(t, cannedResponse{status: 422, body: tc.body})
		err := retryOps["POST status"](t.Context(), h.client)
		if want := "github POST commit status failed (HTTP 422)" + tc.want; err == nil || err.Error() != want {
			t.Errorf("%s:\n got %v\nwant %s", name, err, want)
		}
	}
}

func TestEditComment(t *testing.T) {
	var method, path, body string
	status := http.StatusOK
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		method, path = r.Method, r.URL.Path
		var payload map[string]string
		_ = json.NewDecoder(r.Body).Decode(&payload)
		body = payload["body"]
		w.WriteHeader(status)
	}))
	defer srv.Close()
	c := &GitHubClient{APIBase: srv.URL, Token: "t"}
	if err := c.EditComment(t.Context(), "octo", "repo", 9, "hello"); err != nil {
		t.Fatal(err)
	}
	if method != http.MethodPatch || path != "/repos/octo/repo/issues/comments/9" || body != "hello" {
		t.Errorf("%s %s %q", method, path, body)
	}
	for _, status = range []int{http.StatusNotFound, http.StatusGone} {
		if err := c.EditComment(t.Context(), "octo", "repo", 9, "x"); !errors.Is(err, ErrCommentNotFound) {
			t.Errorf("HTTP %d: err = %v", status, err)
		}
	}
	status = http.StatusForbidden
	if err := c.EditComment(t.Context(), "octo", "repo", 9, "x"); err == nil || errors.Is(err, ErrCommentNotFound) {
		t.Errorf("HTTP 403: err = %v", err)
	}
	method = ""
	if err := c.EditComment(t.Context(), "octo", "repo", 0, "x"); err == nil || method != "" {
		t.Errorf("comment ID 0: err = %v, sent %q", err, method)
	}
}

func TestFindStickyCommentUsesTheClientsMarkerAndBot(t *testing.T) {
	const appMarker = "<!-- devcouncil:app-pr-gate -->"
	comment := func(id int, userType, login, body string) map[string]any {
		return map[string]any{"id": id, "body": body, "user": map[string]string{"type": userType, "login": login}}
	}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		_ = json.NewEncoder(w).Encode([]any{
			comment(1, "User", "app[bot]", appMarker),
			comment(2, "Bot", DefaultStickyBotLogin, StickyMarker+"\nactions"),
			comment(3, "Bot", "app[bot]", StickyMarker),
			comment(4, "Bot", "app[bot]", appMarker+"\napp"),
		})
	}))
	defer srv.Close()

	actions := &GitHubClient{APIBase: srv.URL, Token: "t"}
	if id, body, found, err := actions.FindStickyComment(t.Context(), "o", "r", 1); id != 2 || body != StickyMarker+"\nactions" || !found || err != nil {
		t.Errorf("default marker: %d %q %v %v", id, body, found, err)
	}
	app := &GitHubClient{APIBase: srv.URL, Token: "t", Marker: appMarker, BotLogin: "app[bot]"}
	if id, body, found, err := app.FindStickyComment(t.Context(), "o", "r", 1); id != 4 || body != appMarker+"\napp" || !found || err != nil {
		t.Errorf("app marker: %d %q %v %v", id, body, found, err)
	}
	none := &GitHubClient{APIBase: srv.URL, Token: "t", BotLogin: "nobody[bot]"}
	if id, _, found, err := none.FindStickyComment(t.Context(), "o", "r", 1); id != 0 || found || err != nil {
		t.Errorf("no match: %d %v %v", id, found, err)
	}
}

func TestUpsertStickyCommentRecreatesADeletedComment(t *testing.T) {
	var calls []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		calls = append(calls, r.Method)
		switch r.Method {
		case http.MethodGet:
			fmt.Fprintf(w, `[{"id":7,"body":%q,"user":{"type":"Bot","login":%q}}]`, StickyMarker, DefaultStickyBotLogin)
		case http.MethodPatch:
			w.WriteHeader(http.StatusNotFound)
		case http.MethodPost:
			_, _ = w.Write([]byte(`{"id":8}`))
		}
	}))
	defer srv.Close()
	c := &GitHubClient{APIBase: srv.URL, Token: "t"}
	id, created, err := c.UpsertStickyComment(t.Context(), "o", "r", 1, StickyMarker)
	if id != 8 || !created || err != nil || !slices.Equal(calls, []string{"GET", "PATCH", "POST"}) {
		t.Errorf("id=%d created=%v err=%v calls=%v", id, created, err, calls)
	}
}

func TestCommitStatusTargets(t *testing.T) {
	sha := strings.Repeat("a", 40)
	var got map[string]any
	srv := httptest.NewServer(http.HandlerFunc(func(_ http.ResponseWriter, r *http.Request) {
		got = nil
		_ = json.NewDecoder(r.Body).Decode(&got)
	}))
	defer srv.Close()
	c := &GitHubClient{APIBase: srv.URL, Token: "t"}
	const target = "https://github.com/o/r/actions/runs/1"

	if err := c.CreatePendingStatus(t.Context(), "o", "r", sha, target); err != nil {
		t.Fatal(err)
	}
	if got["state"] != "pending" || got["context"] != StatusContext || got["target_url"] != target || got["description"] == "" {
		t.Errorf("pending status = %v", got)
	}
	if err := c.CreateCommitStatusWithTarget(t.Context(), "o", "r", sha, "failure", "no", target); err != nil {
		t.Fatal(err)
	}
	if got["state"] != "failure" || got["description"] != "no" || got["target_url"] != target {
		t.Errorf("status = %v", got)
	}
	// A link that cannot be used must not cost the pull request its status.
	for _, bad := range []string{"", "javascript:alert(1)", "http://example.com"} {
		if err := c.CreateCommitStatusWithTarget(t.Context(), "o", "r", sha, "error", "x", bad); err != nil {
			t.Fatal(err)
		}
		if _, sent := got["target_url"]; sent || got["state"] != "error" {
			t.Errorf("target %q: status = %v", bad, got)
		}
	}

	got = nil
	if c.CreateCommitStatus(t.Context(), "o", "r", sha, "pending", "x") == nil ||
		c.CreateCommitStatusWithTarget(t.Context(), "o", "r", sha, "pending", "x", target) == nil ||
		c.CreatePendingStatus(t.Context(), "o", "r", "abc", target) == nil || got != nil {
		t.Errorf("a refused status was sent: %v", got)
	}
}
