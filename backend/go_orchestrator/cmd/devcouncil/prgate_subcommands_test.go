package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgateapp"
)

const (
	subTestHeadSHA = "2222222222222222222222222222222222222222"
	subTestBaseSHA = "1111111111111111111111111111111111111111"
)

func TestPRGateAuthSubcommand(t *testing.T) {
	t.Run("public_repo_bypasses_relay", func(t *testing.T) {
		for _, args := range [][]string{
			{"pr-gate", "auth", "--relay-url", "https://relay.example.com", "--repo-visibility", "public"},
			{"pr-gate", "auth", "--relay-url", "https://relay.example.com", "--repo-visibility", "", "--repo-private", "false"},
		} {
			stdout, restoreOut := swapStdout(t)
			stderr, restoreErr := swapStderr(t)
			code := dispatch(args)
			restoreErr()
			restoreOut()
			if code != prgate.ExitPass {
				t.Fatalf("args=%v exit=%d want 0\nstdout=%s\nstderr=%s", args, code, stdout.String(), stderr.String())
			}
			if !strings.Contains(stdout.String(), "public repository detected") {
				t.Fatalf("expected public bypass notice, got %q", stdout.String())
			}
		}
	})

	t.Run("private_repo_oidc_allowed", func(t *testing.T) {
		srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			switch r.URL.Path {
			case "/oidc":
				_, _ = w.Write([]byte(`{"value":"oidc-jwt-123"}`))
			case prgateapp.ActionsOIDCPath:
				_, _ = w.Write([]byte(`{"allowed":true}`))
			default:
				http.NotFound(w, r)
			}
		}))
		defer srv.Close()

		prevClient := prGateAuthHTTPClient
		prGateAuthHTTPClient = srv.Client()
		t.Cleanup(func() { prGateAuthHTTPClient = prevClient })

		t.Setenv("ACTIONS_ID_TOKEN_REQUEST_URL", srv.URL+"/oidc")
		t.Setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "actions-token")

		stdout, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code := dispatch([]string{
			"pr-gate", "auth",
			"--relay-url", srv.URL,
			"--repo-visibility", "private",
			"--repo-private", "true",
		})
		restoreErr()
		restoreOut()
		if code != prgate.ExitPass {
			t.Fatalf("exit=%d want 0\nstdout=%s\nstderr=%s", code, stdout.String(), stderr.String())
		}
	})

	t.Run("private_repo_oidc_denied_exits_2", func(t *testing.T) {
		srv := httptest.NewTLSServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			if r.URL.Path == "/oidc" {
				_, _ = w.Write([]byte(`{"value":"oidc-jwt-123"}`))
				return
			}
			w.WriteHeader(http.StatusForbidden)
			_, _ = w.Write([]byte(`{"error":"quota_exceeded"}`))
		}))
		defer srv.Close()

		prevClient := prGateAuthHTTPClient
		prGateAuthHTTPClient = srv.Client()
		t.Cleanup(func() { prGateAuthHTTPClient = prevClient })

		t.Setenv("ACTIONS_ID_TOKEN_REQUEST_URL", srv.URL+"/oidc")
		t.Setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "actions-token")

		stdout, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code := dispatch([]string{
			"pr-gate", "auth",
			"--relay-url", srv.URL,
			"--repo-visibility", "private",
			"--repo-private", "true",
		})
		restoreErr()
		restoreOut()
		if code != prgate.ExitError {
			t.Fatalf("exit=%d want 2\nstdout=%s\nstderr=%s", code, stdout.String(), stderr.String())
		}
		if !strings.Contains(stdout.String(), "::error::devcouncil pr-gate:") || !strings.Contains(stdout.String(), "quota_exceeded") {
			t.Fatalf("unexpected stdout: %q", stdout.String())
		}
	})
}

type fakePublishGitHub struct {
	mu              sync.Mutex
	liveHeadSHA     string
	liveHeadRepoID  int64
	comments        []prgateapp.IssueComment
	statusPosts     []map[string]string
	commentCreates  []string
	commentUpdates  map[int64]string
	totalWriteCalls int
}

func newFakePublishGitHub(t *testing.T, state *fakePublishGitHub) *httptest.Server {
	t.Helper()
	if state.commentUpdates == nil {
		state.commentUpdates = map[int64]string{}
	}
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		state.mu.Lock()
		defer state.mu.Unlock()

		switch {
		case r.Method == http.MethodPost && strings.HasPrefix(r.URL.Path, "/repos/acme/demo/statuses/"):
			state.totalWriteCalls++
			var body map[string]string
			_ = json.NewDecoder(r.Body).Decode(&body)
			body["_sha"] = strings.TrimPrefix(r.URL.Path, "/repos/acme/demo/statuses/")
			state.statusPosts = append(state.statusPosts, body)
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":1}`))

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/demo/pulls/42":
			w.Header().Set("Content-Type", "application/json")
			var pr prgateapp.PullRequestInfo
			pr.Number = 42
			pr.State = "open"
			pr.Head.SHA = state.liveHeadSHA
			pr.Head.Repo.ID = state.liveHeadRepoID
			pr.Base.SHA = subTestBaseSHA
			pr.Base.Repo.ID = 1001
			_ = json.NewEncoder(w).Encode(pr)

		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/demo/issues/42/comments":
			w.Header().Set("Content-Type", "application/json")
			_ = json.NewEncoder(w).Encode(state.comments)

		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/demo/issues/42/comments":
			state.totalWriteCalls++
			var body struct {
				Body string `json:"body"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			state.commentCreates = append(state.commentCreates, body.Body)
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":999}`))

		case r.Method == http.MethodPatch && strings.HasPrefix(r.URL.Path, "/repos/acme/demo/issues/comments/"):
			state.totalWriteCalls++
			var body struct {
				Body string `json:"body"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			var id int64
			_ = json.Unmarshal([]byte(strings.TrimPrefix(r.URL.Path, "/repos/acme/demo/issues/comments/")), &id)
			state.commentUpdates[id] = body.Body
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write([]byte(`{"id":777}`))

		default:
			http.NotFound(w, r)
		}
	}))
	t.Cleanup(srv.Close)
	return srv
}

func writePublishFixtures(t *testing.T, dir string, headRepoID int64) (string, string, string) {
	t.Helper()
	metaPath := filepath.Join(dir, "pr-gate-meta.json")
	jsonPath := filepath.Join(dir, "pr-gate.json")
	mdPath := filepath.Join(dir, "pr-gate.md")

	meta := map[string]any{
		"schema":       prGateMetaSchema,
		"pr_number":    42,
		"head_sha":     subTestHeadSHA,
		"base_sha":     subTestBaseSHA,
		"head_repo_id": headRepoID,
		"base_repo_id": 1001,
	}
	metaBytes, _ := json.Marshal(meta)
	if err := os.WriteFile(metaPath, metaBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	rep := map[string]any{
		"schema":             prgate.SchemaVersion,
		"outcome":            prgate.OutcomeSuccess,
		"should_post":        true,
		"status_state":       prgate.OutcomeSuccess,
		"status_description": "DevCouncil PR Gate passed",
		"head_sha":           subTestHeadSHA,
	}
	repBytes, _ := json.Marshal(rep)
	if err := os.WriteFile(jsonPath, repBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	md := prgate.StickyMarker + "\n### DevCouncil PR Gate: PASS\n"
	if err := os.WriteFile(mdPath, []byte(md), 0o644); err != nil {
		t.Fatal(err)
	}
	return metaPath, jsonPath, mdPath
}

func TestPRGatePublishDirectMode(t *testing.T) {
	t.Run("fork_pr_skips_all_github_writes", func(t *testing.T) {
		state := &fakePublishGitHub{}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		_, jsonPath, mdPath := writePublishFixtures(t, dir, 9001)

		t.Setenv("GH_TOKEN", "ghs_test")
		stdout, restoreOut := swapStdout(t)
		code := dispatch([]string{
			"pr-gate", "publish",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "9001",
			"--pr-number", "42",
			"--head-sha", subTestHeadSHA,
			"--report-json", jsonPath,
			"--report-markdown", mdPath,
		})
		restoreOut()
		if code != prgate.ExitPass {
			t.Fatalf("exit=%d want 0\nstdout=%s", code, stdout.String())
		}
		if state.totalWriteCalls != 0 {
			t.Fatalf("expected 0 GitHub write calls on fork PR, got %d", state.totalWriteCalls)
		}
	})

	t.Run("same_repo_updates_bot_comment_ignores_user_hijack", func(t *testing.T) {
		var userHijack, botSticky prgateapp.IssueComment
		userHijack.ID = 10
		userHijack.User.Type = "User"
		userHijack.User.Login = "attacker"
		userHijack.Body = prgate.StickyMarker + "\nhijack"

		botSticky.ID = 777
		botSticky.User.Type = "Bot"
		botSticky.User.Login = "github-actions[bot]"
		botSticky.Body = prgate.StickyMarker + "\nold"

		state := &fakePublishGitHub{
			comments: []prgateapp.IssueComment{userHijack, botSticky},
		}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		_, jsonPath, mdPath := writePublishFixtures(t, dir, 1001)

		t.Setenv("GH_TOKEN", "ghs_test")
		stdout, restoreOut := swapStdout(t)
		code := dispatch([]string{
			"pr-gate", "publish",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "1001",
			"--pr-number", "42",
			"--head-sha", subTestHeadSHA,
			"--report-json", jsonPath,
			"--report-markdown", mdPath,
		})
		restoreOut()
		if code != prgate.ExitPass {
			t.Fatalf("exit=%d want 0\nstdout=%s", code, stdout.String())
		}
		if len(state.statusPosts) != 1 || state.statusPosts[0]["state"] != "success" || state.statusPosts[0]["_sha"] != subTestHeadSHA {
			t.Fatalf("unexpected status posts: %+v", state.statusPosts)
		}
		if len(state.commentCreates) != 0 {
			t.Fatalf("expected update instead of create, got creates=%d", len(state.commentCreates))
		}
		if _, ok := state.commentUpdates[777]; !ok {
			t.Fatalf("expected bot comment 777 to be updated, got updates=%v", state.commentUpdates)
		}
		if _, hijacked := state.commentUpdates[10]; hijacked {
			t.Fatal("user-authored comment with sticky marker must never be updated")
		}
	})
}

func TestPRGatePublishWorkflowRunMode(t *testing.T) {
	t.Run("happy_path_fork_pr_posts_status_and_creates_comment", func(t *testing.T) {
		state := &fakePublishGitHub{
			liveHeadSHA:    subTestHeadSHA,
			liveHeadRepoID: 9001,
		}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		writePublishFixtures(t, dir, 9001)

		t.Setenv("GH_TOKEN", "ghs_test")
		stdout, restoreOut := swapStdout(t)
		code := dispatch([]string{
			"pr-gate", "publish",
			"--workflow-run",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "9001",
			"--head-sha", subTestHeadSHA,
			"--artifacts-dir", dir,
			"--analysis-result", "success",
		})
		restoreOut()
		if code != prgate.ExitPass {
			t.Fatalf("exit=%d want 0\nstdout=%s", code, stdout.String())
		}
		if len(state.statusPosts) != 1 || state.statusPosts[0]["state"] != "success" {
			t.Fatalf("unexpected status posts: %+v", state.statusPosts)
		}
		if len(state.commentCreates) != 1 || !strings.HasPrefix(state.commentCreates[0], prgate.StickyMarker) {
			t.Fatalf("unexpected comment creates: %+v", state.commentCreates)
		}
	})

	t.Run("symlink_artifact_fails_closed_with_error_status", func(t *testing.T) {
		if runtime.GOOS == "windows" {
			t.Skip("symlink test requires unix")
		}
		state := &fakePublishGitHub{
			liveHeadSHA:    subTestHeadSHA,
			liveHeadRepoID: 9001,
		}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		_, _, mdPath := writePublishFixtures(t, dir, 9001)
		realMD := filepath.Join(t.TempDir(), "real.md")
		if err := os.WriteFile(realMD, []byte(prgate.StickyMarker+"\nreal\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		_ = os.Remove(mdPath)
		if err := os.Symlink(realMD, mdPath); err != nil {
			t.Fatal(err)
		}

		t.Setenv("GH_TOKEN", "ghs_test")
		stdout, restoreOut := swapStdout(t)
		code := dispatch([]string{
			"pr-gate", "publish",
			"--workflow-run",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "9001",
			"--head-sha", subTestHeadSHA,
			"--artifacts-dir", dir,
			"--analysis-result", "success",
		})
		restoreOut()
		if code != prgate.ExitError {
			t.Fatalf("exit=%d want 2\nstdout=%s", code, stdout.String())
		}
		if len(state.statusPosts) != 1 || state.statusPosts[0]["state"] != "error" || state.statusPosts[0]["_sha"] != subTestHeadSHA {
			t.Fatalf("expected fail-closed error status on head SHA, got %+v", state.statusPosts)
		}
	})

	t.Run("oversized_markdown_fails_closed_with_error_status", func(t *testing.T) {
		state := &fakePublishGitHub{
			liveHeadSHA:    subTestHeadSHA,
			liveHeadRepoID: 9001,
		}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		_, _, mdPath := writePublishFixtures(t, dir, 9001)
		bigMD := prgate.StickyMarker + "\n" + strings.Repeat("x", prGateMaxMarkdownSize)
		if err := os.WriteFile(mdPath, []byte(bigMD), 0o644); err != nil {
			t.Fatal(err)
		}

		t.Setenv("GH_TOKEN", "ghs_test")
		code := dispatch([]string{
			"pr-gate", "publish",
			"--workflow-run",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "9001",
			"--head-sha", subTestHeadSHA,
			"--artifacts-dir", dir,
			"--analysis-result", "success",
		})
		if code != prgate.ExitError {
			t.Fatalf("exit=%d want 2", code)
		}
		if len(state.statusPosts) != 1 || state.statusPosts[0]["state"] != "error" || !strings.Contains(state.statusPosts[0]["description"], "size cap") {
			t.Fatalf("expected fail-closed size cap error status, got %+v", state.statusPosts)
		}
	})

	t.Run("live_sha_mismatch_fails_closed_with_error_status", func(t *testing.T) {
		state := &fakePublishGitHub{
			liveHeadSHA:    "3333333333333333333333333333333333333333",
			liveHeadRepoID: 9001,
		}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		writePublishFixtures(t, dir, 9001)

		t.Setenv("GH_TOKEN", "ghs_test")
		code := dispatch([]string{
			"pr-gate", "publish",
			"--workflow-run",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "9001",
			"--head-sha", subTestHeadSHA,
			"--artifacts-dir", dir,
			"--analysis-result", "success",
		})
		if code != prgate.ExitError {
			t.Fatalf("exit=%d want 2", code)
		}
		if len(state.statusPosts) != 1 || state.statusPosts[0]["state"] != "error" || !strings.Contains(state.statusPosts[0]["description"], "live PR head SHA") {
			t.Fatalf("expected fail-closed live SHA mismatch error status, got %+v", state.statusPosts)
		}
	})

	t.Run("analysis_not_success_blocks_success_status", func(t *testing.T) {
		state := &fakePublishGitHub{
			liveHeadSHA:    subTestHeadSHA,
			liveHeadRepoID: 9001,
		}
		srv := newFakePublishGitHub(t, state)
		dir := t.TempDir()
		writePublishFixtures(t, dir, 9001)

		t.Setenv("GH_TOKEN", "ghs_test")
		code := dispatch([]string{
			"pr-gate", "publish",
			"--workflow-run",
			"--api-base", srv.URL,
			"--repo", "acme/demo",
			"--repo-id", "1001",
			"--head-repo-id", "9001",
			"--head-sha", subTestHeadSHA,
			"--artifacts-dir", dir,
			"--analysis-result", "failure",
		})
		if code != prgate.ExitError {
			t.Fatalf("exit=%d want 2", code)
		}
		if len(state.statusPosts) != 1 || state.statusPosts[0]["state"] != "error" || !strings.Contains(state.statusPosts[0]["description"], "analysis job did not succeed") {
			t.Fatalf("expected fail-closed analysis job error status, got %+v", state.statusPosts)
		}
	})
}
