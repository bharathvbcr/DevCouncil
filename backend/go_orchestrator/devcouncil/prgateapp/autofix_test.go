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
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

type fakeAutoFixRunner struct {
	mu    sync.Mutex
	calls []AutoFixPatchRequest
	res   AutoFixPatchResult
	err   error
}

func (f *fakeAutoFixRunner) RunAutoFixPatch(_ context.Context, req AutoFixPatchRequest) (AutoFixPatchResult, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	f.calls = append(f.calls, req)
	return f.res, f.err
}

func makeCheckRunAutoFixPayload(t *testing.T, sameRepo bool) []byte {
	t.Helper()
	repo := RepositoryBody{
		ID:         42,
		Name:       "widget",
		FullName:   "acme/widget",
		Private:    true,
		Visibility: "private",
		CloneURL:   "https://github.com/acme/widget.git",
		Owner: AccountOwner{
			ID:    1001,
			Login: "acme",
			Type:  "Organization",
		},
	}
	headRepo := repo
	if !sameRepo {
		headRepo.ID = 9999
		headRepo.FullName = "forker/widget"
	}
	ev := CheckRunEvent{
		Action: "requested_action",
		CheckRun: CheckRunBody{
			ID:      555,
			Name:    CheckRunName,
			HeadSHA: testHeadSHA,
			PullRequests: []CheckRunPullRequest{
				{
					Number: 42,
					Base: GitCommitRef{
						SHA:  testBaseSHA,
						Ref:  "main",
						Repo: &repo,
					},
					Head: GitCommitRef{
						SHA:  testHeadSHA,
						Ref:  "fix/pr-gate",
						Repo: &headRepo,
					},
				},
			},
		},
		RequestedAction: RequestedAction{Identifier: AutoFixActionIdentifier},
		Repository:      repo,
		Installation:    InstallationRef{ID: 777},
	}
	b, err := json.Marshal(ev)
	if err != nil {
		t.Fatalf("marshal check_run payload: %v", err)
	}
	return b
}

func TestRelayEntitlementClientAutoFixDebitAndRefund(t *testing.T) {
	var debitSeen, refundSeen bool
	ts := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		if !VerifyAppServiceSignature(testAppSecret, r.Method, r.URL.Path, r.Header.Get(HeaderAppTimestamp), body, r.Header.Get(HeaderAppSignature)) {
			http.Error(w, "bad sig", http.StatusUnauthorized)
			return
		}
		switch r.URL.Path {
		case DefaultAutoFixDebitPath:
			debitSeen = true
			_ = json.NewEncoder(w).Encode(map[string]any{
				"allowed":           true,
				"debit_id":          "deb_123",
				"credits_debited":   100,
				"remaining_credits": 900,
				"tier":              "pro",
			})
		case DefaultAutoFixRefundPath:
			refundSeen = true
			_ = json.NewEncoder(w).Encode(map[string]any{
				"refunded":         true,
				"debit_id":         "deb_123",
				"credits_refunded": 100,
			})
		default:
			http.NotFound(w, r)
		}
	}))
	defer ts.Close()

	client := &RelayEntitlementClient{
		BaseURL:      ts.URL,
		ServiceToken: testAppSecret,
		Now:          func() time.Time { return time.Unix(1_700_000_000, 0) },
	}

	deb, err := client.DebitAutoFixCredit(context.Background(), AutoFixDebitRequest{
		HeadSHA:        testHeadSHA,
		HeadRef:        "fix/pr-gate",
		InstallationID: 777,
		RepositoryID:   "42",
		RepositoryName: "acme/widget",
		IdempotencyKey: "del-1",
	})
	if err != nil || !deb.Allowed || deb.DebitID != "deb_123" || !debitSeen {
		t.Fatalf("unexpected debit result: res=%+v err=%v seen=%v", deb, err, debitSeen)
	}

	ref, err := client.RefundAutoFixCredit(context.Background(), AutoFixRefundRequest{
		DebitID:        "deb_123",
		InstallationID: 777,
		RepositoryID:   "42",
		RepositoryName: "acme/widget",
		Reason:         "stale_head_sha",
		IdempotencyKey: "del-1:refund",
	})
	if err != nil || !ref.Refunded || !refundSeen {
		t.Fatalf("unexpected refund result: res=%+v err=%v seen=%v", ref, err, refundSeen)
	}
}

func TestHTTPGitHubClientCreateAutoFixCommitGuardrailsAndFlow(t *testing.T) {
	privKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}

	var mu sync.Mutex
	var tokenPerms []map[string]string
	var sawForceFalse bool
	refStatus := http.StatusOK

	const (
		baseTreeSHA  = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
		newBlobSHA   = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
		newTreeSHA   = "cccccccccccccccccccccccccccccccccccccccc"
		newCommitSHA = "dddddddddddddddddddddddddddddddddddddddd"
	)

	ghServer := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/app/installations/777/access_tokens":
			var payload struct {
				Permissions map[string]string `json:"permissions"`
			}
			_ = json.Unmarshal(body, &payload)
			mu.Lock()
			tokenPerms = append(tokenPerms, payload.Permissions)
			mu.Unlock()
			_ = json.NewEncoder(w).Encode(map[string]string{"token": "ghs_ephemeral_write_token"})
		case r.Method == http.MethodGet && r.URL.Path == "/repos/acme/widget/git/commits/"+testHeadSHA:
			_ = json.NewEncoder(w).Encode(map[string]any{
				"sha":  testHeadSHA,
				"tree": map[string]string{"sha": baseTreeSHA},
			})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/git/blobs":
			_ = json.NewEncoder(w).Encode(map[string]string{"sha": newBlobSHA})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/git/trees":
			_ = json.NewEncoder(w).Encode(map[string]string{"sha": newTreeSHA})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/acme/widget/git/commits":
			_ = json.NewEncoder(w).Encode(map[string]string{"sha": newCommitSHA})
		case r.Method == http.MethodPatch && r.URL.Path == "/repos/acme/widget/git/refs/heads/fix/pr-gate":
			var refReq struct {
				SHA   string `json:"sha"`
				Force bool   `json:"force"`
			}
			_ = json.Unmarshal(body, &refReq)
			mu.Lock()
			sawForceFalse = !refReq.Force && refReq.SHA == newCommitSHA
			status := refStatus
			mu.Unlock()
			w.WriteHeader(status)
			_ = json.NewEncoder(w).Encode(map[string]any{"ref": "refs/heads/fix/pr-gate"})
		default:
			t.Errorf("unexpected GitHub API call: %s %s", r.Method, r.URL.Path)
			http.NotFound(w, r)
		}
	}))
	defer ghServer.Close()

	client := &HTTPGitHubClient{
		AppID:      "12345",
		PrivateKey: privKey,
		APIBase:    ghServer.URL,
	}

	// Guardrail checks: must reject binary, symlink mode, and limit overflow BEFORE calling GitHub API.
	if _, err := client.CreateAutoFixCommit(context.Background(), AutoFixCommitRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", HeadRef: "fix/pr-gate", ParentSHA: testHeadSHA,
		Message: "fix", Changes: []AutoFixFileChange{{Path: "bin.dat", Content: []byte{0x00, 0x01}}},
	}); !errors.Is(err, ErrPatchRejected) {
		t.Fatalf("expected ErrPatchRejected for binary file, got %v", err)
	}
	if _, err := client.CreateAutoFixCommit(context.Background(), AutoFixCommitRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", HeadRef: "fix/pr-gate", ParentSHA: testHeadSHA,
		Message: "fix", Changes: []AutoFixFileChange{{Path: "link", Content: []byte("/etc/passwd"), Mode: "120000"}},
	}); !errors.Is(err, ErrPatchRejected) {
		t.Fatalf("expected ErrPatchRejected for symlink mode, got %v", err)
	}
	if _, err := client.CreateAutoFixCommit(context.Background(), AutoFixCommitRequest{
		InstallationID: 777, Owner: "acme", Repo: "widget", HeadRef: "fix/pr-gate", ParentSHA: testHeadSHA,
		Message: "fix", MaxBytes: 4, Changes: []AutoFixFileChange{{Path: "a.txt", Content: []byte("12345")}},
	}); !errors.Is(err, ErrPatchRejected) {
		t.Fatalf("expected ErrPatchRejected for size overflow, got %v", err)
	}
	if len(tokenPerms) != 0 {
		t.Fatalf("guardrail rejections must happen before any GitHub API call, got %d token calls", len(tokenPerms))
	}

	// Happy path: mints contents:write token and updates ref with force:false.
	res, err := client.CreateAutoFixCommit(context.Background(), AutoFixCommitRequest{
		InstallationID: 777,
		Owner:          "acme",
		Repo:           "widget",
		HeadRef:        "fix/pr-gate",
		ParentSHA:      testHeadSHA,
		Message:        "fix: repair failing check",
		Changes:        []AutoFixFileChange{{Path: "main.go", Content: []byte("package main\n")}},
	})
	if err != nil {
		t.Fatalf("CreateAutoFixCommit failed: %v", err)
	}
	if res.CommitSHA != newCommitSHA || res.Ref != "refs/heads/fix/pr-gate" || !sawForceFalse {
		t.Fatalf("unexpected commit result: %+v sawForceFalse=%v", res, sawForceFalse)
	}
	if len(tokenPerms) != 1 || tokenPerms[0]["contents"] != "write" {
		t.Fatalf("expected single contents:write token mint, got %+v", tokenPerms)
	}

	// Verify CreateInstallationToken remains strictly read-only.
	if _, err := client.CreateInstallationToken(context.Background(), 777, "widget"); err != nil {
		t.Fatalf("CreateInstallationToken failed: %v", err)
	}
	if tokenPerms[1]["contents"] != "read" || tokenPerms[1]["checks"] != "write" {
		t.Fatalf("CreateInstallationToken must remain contents:read, got %+v", tokenPerms[1])
	}

	// Stale head SHA (HTTP 422) must return ErrStaleHeadSHA.
	mu.Lock()
	refStatus = http.StatusUnprocessableEntity
	mu.Unlock()
	if _, err := client.CreateAutoFixCommit(context.Background(), AutoFixCommitRequest{
		InstallationID: 777,
		Owner:          "acme",
		Repo:           "widget",
		HeadRef:        "fix/pr-gate",
		ParentSHA:      testHeadSHA,
		Message:        "fix: repair failing check",
		Changes:        []AutoFixFileChange{{Path: "main.go", Content: []byte("package main\n")}},
	}); !errors.Is(err, ErrStaleHeadSHA) {
		t.Fatalf("expected ErrStaleHeadSHA on 422, got %v", err)
	}
}

func TestServerCheckRunRequestedActionAutoFixAndStaleSHARefund(t *testing.T) {
	gh := &fakeGitHub{}
	ent := &fakeEntitlement{
		debitResult:  AutoFixDebitResult{Allowed: true, DebitID: "deb_99", CreditsDebited: 100},
		refundResult: AutoFixRefundResult{Refunded: true, DebitID: "deb_99", CreditsRefunded: 100},
	}
	afRunner := &fakeAutoFixRunner{
		res: AutoFixPatchResult{
			CommitMessage: "fix: resolve blocking finding",
			Changes:       []AutoFixFileChange{{Path: "pkg/a.go", Content: []byte("package pkg\n")}},
		},
	}

	srv := NewServer(ServerConfig{
		WebhookSecret: testSecret,
		GitHub:        gh,
		Entitlements:  ent,
		AutoFixRunner: afRunner,
		WorkerCount:   2,
	})
	defer srv.Shutdown(context.Background())

	// 1. Fork PR must be ignored cleanly without debiting or running Manvi.
	forkBody := makeCheckRunAutoFixPayload(t, false)
	rec := postWebhook(srv.Handler(), forkBody, ComputeWebhookSignature(testSecret, forkBody), "del-fork", "check_run")
	if rec.Code != http.StatusOK || !strings.Contains(rec.Body.String(), "ignored_fork_pr") {
		t.Fatalf("expected fork PR to be ignored, got %d %s", rec.Code, rec.Body.String())
	}
	if len(ent.debitCalls) != 0 {
		t.Fatalf("fork PR must not debit credits")
	}

	// 2. Same-repo PR happy path: debits credit, runs patch runner, publishes commit.
	sameBody := makeCheckRunAutoFixPayload(t, true)
	rec = postWebhook(srv.Handler(), sameBody, ComputeWebhookSignature(testSecret, sameBody), "del-ok", "check_run")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d %s", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if len(ent.debitCalls) != 1 || len(ent.refundCalls) != 0 {
		t.Fatalf("expected 1 debit and 0 refunds, got debits=%d refunds=%d", len(ent.debitCalls), len(ent.refundCalls))
	}
	if len(gh.commitCalls) != 1 || gh.commitCalls[0].HeadRef != "fix/pr-gate" || gh.commitCalls[0].ParentSHA != testHeadSHA {
		t.Fatalf("unexpected commit calls: %+v", gh.commitCalls)
	}
	finals := gh.finalCheckRuns()
	if len(finals) != 1 || finals[0].Conclusion != "success" {
		t.Fatalf("expected success final check run, got %+v", finals)
	}

	// 3. Stale head SHA conflict: refunds debited credit and posts action_required notice.
	gh.mu.Lock()
	gh.commitErr = ErrStaleHeadSHA
	gh.mu.Unlock()

	rec = postWebhook(srv.Handler(), sameBody, ComputeWebhookSignature(testSecret, sameBody), "del-stale", "check_run")
	if rec.Code != http.StatusAccepted {
		t.Fatalf("expected 202 Accepted, got %d %s", rec.Code, rec.Body.String())
	}
	waitIdle(t, srv)

	if len(ent.refundCalls) != 1 || ent.refundCalls[0].DebitID != "deb_99" || ent.refundCalls[0].Reason != "stale_head_sha" {
		t.Fatalf("expected stale_head_sha refund, got %+v", ent.refundCalls)
	}
	finals = gh.finalCheckRuns()
	if len(finals) != 2 || finals[1].Conclusion != "action_required" || !strings.Contains(finals[1].Output.Summary, "refunded") {
		t.Fatalf("expected action_required refund notice, got %+v", finals)
	}
}

func TestCollectValidatedWorkingTreeChangesRejectsSymlinkEscapeAndBinary(t *testing.T) {
	dir := t.TempDir()
	runGit := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v (%s)", args, err, out)
		}
	}
	runGit("init", "--quiet")
	if err := os.WriteFile(filepath.Join(dir, "hello.txt"), []byte("hello\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", "hello.txt")
	runGit("commit", "-m", "init", "--quiet")

	// Valid text modification passes.
	if err := os.WriteFile(filepath.Join(dir, "hello.txt"), []byte("hello fixed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	changes, err := collectValidatedWorkingTreeChanges(dir, " M hello.txt\x00", 10, 1024)
	if err != nil || len(changes) != 1 || string(changes[0].Content) != "hello fixed\n" {
		t.Fatalf("expected valid text change, got changes=%+v err=%v", changes, err)
	}

	// Symlink must be rejected.
	outside := filepath.Join(t.TempDir(), "secret.txt")
	_ = os.WriteFile(outside, []byte("secret"), 0o644)
	if err := os.Symlink(outside, filepath.Join(dir, "escape")); err != nil {
		t.Fatal(err)
	}
	if _, err := collectValidatedWorkingTreeChanges(dir, "?? escape\x00", 10, 1024); !errors.Is(err, ErrPatchRejected) {
		t.Fatalf("expected ErrPatchRejected for symlink, got %v", err)
	}
}

func TestResolveBinaryPathAbsAndOutsideCheckout(t *testing.T) {
	base := t.TempDir()
	binDir := filepath.Join(base, "bin")
	repoDir := filepath.Join(base, "repo")
	if err := os.MkdirAll(binDir, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(repoDir, 0o700); err != nil {
		t.Fatal(err)
	}
	hostBin := filepath.Join(binDir, "manvi")
	if err := os.WriteFile(hostBin, []byte("#!/bin/sh\nexit 0\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	// Resolve relative path from base directory to an absolute path outside repoDir.
	origWD, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	defer func() { _ = os.Chdir(origWD) }()
	if err := os.Chdir(base); err != nil {
		t.Fatal(err)
	}

	resolved, err := resolveBinaryPath("./bin/manvi")
	if err != nil {
		t.Fatalf("resolveBinaryPath relative: %v", err)
	}
	if !filepath.IsAbs(resolved) {
		t.Fatalf("expected absolute path, got %q", resolved)
	}
	if err := ensurePathOutside(repoDir, resolved); err != nil {
		t.Fatalf("expected resolved host binary outside repoDir, got %v", err)
	}

	// A binary inside repoDir must be rejected even when given as a relative path.
	repoBin := filepath.Join(repoDir, "manvi")
	if err := os.WriteFile(repoBin, []byte("#!/bin/sh\nexit 0\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	resolvedInside, err := resolveBinaryPath("./repo/manvi")
	if err != nil {
		t.Fatalf("resolveBinaryPath inside repo: %v", err)
	}
	if err := ensurePathOutside(repoDir, resolvedInside); err == nil {
		t.Fatalf("expected ensurePathOutside to reject binary inside checkout: %q", resolvedInside)
	}
}
