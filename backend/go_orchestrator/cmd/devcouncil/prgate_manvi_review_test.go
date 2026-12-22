package main

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestRunManviReviewActionInvokesRefreshDevMapIndexAndBoundsOutput(t *testing.T) {
	tmp := t.TempDir()
	argsFile := filepath.Join(tmp, "args.txt")
	envFile := filepath.Join(tmp, "env.txt")
	fakeManvi := filepath.Join(tmp, "manvi")
	script := `#!/bin/sh
set -eu
printf '%s\n' "$@" > "` + argsFile + `"
printf 'MAP=%s\nVERIFY=%s\nREDACT=%s\n' "${MANVI_MAP_BINARY:-}" "${MANVI_VERIFY_BINARY:-}" "${MANVI_REDACT_BINARY:-}" > "` + envFile + `"
cat <<'JSON'
{"summary":"Looks good overall","comments":[{"path":"pkg/foo.go","line":12,"body":"Check error return","severity":"warning"}]}
JSON
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	repoDir := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(repoDir, 0o755); err != nil {
		t.Fatalf("mkdir repo: %v", err)
	}

	req, raw, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
		ManviBin:    fakeManvi,
		DevmapBin:   "/opt/bin/devmap",
		DCVerifyBin: "/opt/bin/dcverify",
		DCRedactBin: "/opt/bin/dcredact",
		RepoRoot:    repoDir,
		BaseSHA:     baseSHA,
		HeadSHA:     headSHA,
		AllowEgress: "anthropic",
		Timeout:     15 * time.Second,
	})
	if err != nil {
		t.Fatalf("runManviReviewAction error: %v", err)
	}
	if len(raw) == 0 || req == nil {
		t.Fatalf("expected non-empty request and raw json")
	}
	if req.Body != "Looks good overall" || len(req.Comments) != 1 || req.Comments[0].Path != "pkg/foo.go" {
		t.Fatalf("unexpected review request: %+v", req)
	}

	gotArgsBytes, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("read args file: %v", err)
	}
	gotArgs := string(gotArgsBytes)
	for _, want := range []string{
		"review\n",
		"--checkout\n" + repoDir + "\n",
		"--base\n" + baseSHA + "\n",
		"--head\n" + headSHA + "\n",
		"--json\n",
		"--refresh-devmap-index\n",
		"--allow-egress\nanthropic\n",
	} {
		if !strings.Contains(gotArgs, want) {
			t.Fatalf("expected %q in manvi args, got:\n%s", want, gotArgs)
		}
	}

	gotEnvBytes, err := os.ReadFile(envFile)
	if err != nil {
		t.Fatalf("read env file: %v", err)
	}
	gotEnv := string(gotEnvBytes)
	for _, want := range []string{
		"MAP=/opt/bin/devmap",
		"VERIFY=/opt/bin/dcverify",
		"REDACT=/opt/bin/dcredact",
	} {
		if !strings.Contains(gotEnv, want) {
			t.Fatalf("expected %q in manvi env, got:\n%s", want, gotEnv)
		}
	}
}

func TestRunManviReviewActionRejectsOversizedOutput(t *testing.T) {
	tmp := t.TempDir()
	fakeManvi := filepath.Join(tmp, "manvi")
	// Emit slightly over MaxReviewArtifactBytes (2 MiB).
	script := `#!/bin/sh
dd if=/dev/zero bs=1024 count=2100 2>/dev/null | tr '\0' 'a'
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	_, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
		ManviBin: fakeManvi,
		RepoRoot: tmp,
		BaseSHA:  strings.Repeat("a", 40),
		HeadSHA:  strings.Repeat("b", 40),
		Timeout:  15 * time.Second,
	})
	if err == nil || !strings.Contains(err.Error(), "exceeded") {
		t.Fatalf("expected oversized output error, got: %v", err)
	}
}

func TestBuildPRGateReviewRequestFiltersAndCaps(t *testing.T) {
	headSHA := strings.Repeat("c", 40)
	comments := make([]prgate.PullRequestReviewComment, 0, 54)
	comments = append(comments,
		prgate.PullRequestReviewComment{Path: "../etc/passwd", Line: 1, Body: "bad path"},
		prgate.PullRequestReviewComment{Path: "pkg/ok.go", Line: 0, Body: "non-positive line"},
	)
	for i := 1; i <= 52; i++ {
		comments = append(comments, prgate.PullRequestReviewComment{
			Path: "pkg/ok.go",
			Line: i,
			Body: "comment body",
		})
	}
	req, ok := boundPRGateReviewRequest(prgate.PullRequestReviewRequest{
		CommitID: headSHA,
		Body:     "Review summary",
		Event:    "COMMENT",
		Comments: comments,
	})
	if !ok {
		t.Fatalf("expected ok=true")
	}
	if req.CommitID != headSHA || req.Event != "COMMENT" {
		t.Fatalf("unexpected header: %+v", req)
	}
	if len(req.Comments) != 50 {
		t.Fatalf("comments = %d, want 50", len(req.Comments))
	}
	if !strings.Contains(req.Body, "4 additional review comment(s) were omitted") {
		t.Fatalf("expected omitted count in body, got:\n%s", req.Body)
	}
}

func TestRunPRGateActionRejectsInvalidReviewModeAndUntrustedManvi(t *testing.T) {
	tmp := t.TempDir()
	baseSHA := strings.Repeat("1", 40)
	headSHA := strings.Repeat("2", 40)

	if code := runPRGateAction([]string{
		"--mode", "enforce",
		"--review-mode", "bogus",
		"--repo", tmp,
		"--base", baseSHA,
		"--head", headSHA,
	}); code != prgate.ExitUsage {
		t.Fatalf("invalid review-mode exit code = %d, want %d", code, prgate.ExitUsage)
	}

	binDir := filepath.Join(tmp, "outside-bin")
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		t.Fatalf("mkdir binDir: %v", err)
	}
	for _, name := range []string{"devmap", "dcverify"} {
		if err := os.WriteFile(filepath.Join(binDir, name), []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatalf("write %s: %v", name, err)
		}
	}
	repoDir := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(repoDir, 0o755); err != nil {
		t.Fatalf("mkdir repo: %v", err)
	}
	// Place a fake manvi inside the untrusted repo dir and verify it is rejected.
	untrustedManvi := filepath.Join(repoDir, "manvi")
	if err := os.WriteFile(untrustedManvi, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("write untrusted manvi: %v", err)
	}

	if code := runPRGateAction([]string{
		"--mode", "enforce",
		"--review-mode", "manvi-review",
		"--repo", repoDir,
		"--workspace", repoDir,
		"--bin-dir", binDir,
		"--dcredact", makeFakeDCRedactForPRGate(t),
		"--manvi", untrustedManvi,
		"--base", baseSHA,
		"--head", headSHA,
	}); code != prgate.ExitError {
		t.Fatalf("untrusted manvi exit code = %d, want %d", code, prgate.ExitError)
	}
}

func TestRunPRGateActionManviReviewForkSafetyAndSameRepoPost(t *testing.T) {
	var reviewPosts []prgate.PullRequestReviewRequest
	var statusPosts int
	var commentPosts int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		switch {
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/reviews"):
			var req prgate.PullRequestReviewRequest
			if err := json.Unmarshal(body, &req); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			reviewPosts = append(reviewPosts, req)
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":99,"html_url":"https://github.com/o/r/pull/7#pullrequestreview-99"}`))
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
			statusPosts++
			w.WriteHeader(http.StatusCreated)
		case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/comments"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[]`))
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/comments"):
			commentPosts++
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":101,"body":"ok"}`))
		default:
			w.WriteHeader(http.StatusOK)
		}
	}))
	defer srv.Close()

	// Create a minimal repo dir (not a real git repo; pr-gate will degrade cleanly
	// in advisory mode while still exercising manvi-review artifact + fork/same-repo posting).
	tmp := t.TempDir()
	repoDir := filepath.Join(tmp, "repo")
	binDir := filepath.Join(tmp, "bin")
	if err := os.MkdirAll(repoDir, 0o755); err != nil {
		t.Fatalf("mkdir repo: %v", err)
	}
	if err := os.MkdirAll(binDir, 0o755); err != nil {
		t.Fatalf("mkdir bin: %v", err)
	}
	for _, name := range []string{"devmap", "dcverify"} {
		if err := os.WriteFile(filepath.Join(binDir, name), []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
			t.Fatalf("write %s: %v", name, err)
		}
	}
	fakeManvi := filepath.Join(binDir, "manvi")
	secretToken := "ghp_1234567890abcdefghijklmnopqrstuvwxyz"
	manviScript := `#!/bin/sh
cat <<'JSON'
{"summary":"Found issue with ` + secretToken + `","comments":[{"path":"pkg/app.go","line":7,"body":"Avoid logging ` + secretToken + `","severity":"warning"}]}
JSON
`
	if err := os.WriteFile(fakeManvi, []byte(manviScript), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	t.Setenv("GITHUB_TOKEN", "test-token")

	fakeDCRedact := makeFakeDCRedactForPRGate(t)

	// 1. Fork PR: must write pr-review.json + pr-review-status.json + review_json output, and perform ZERO GitHub write calls.
	forkOutDir := filepath.Join(tmp, "fork-out")
	forkGHOut := filepath.Join(tmp, "fork-gh-output")
	t.Setenv("GITHUB_OUTPUT", forkGHOut)
	_ = runPRGateAction([]string{
		"--mode", "advisory",
		"--review-mode", "manvi-review",
		"--repo", repoDir,
		"--workspace", repoDir,
		"--bin-dir", binDir,
		"--dcredact", fakeDCRedact,
		"--base", baseSHA,
		"--head", headSHA,
		"--out-dir", forkOutDir,
		"--github-repository", "o/r",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "999",
		"--pr-number", "7",
		"--github-api-base", srv.URL,
	})
	if len(reviewPosts) != 0 || statusPosts != 0 || commentPosts != 0 {
		t.Fatalf("fork PR must skip all GitHub writes, got reviews=%d statuses=%d comments=%d", len(reviewPosts), statusPosts, commentPosts)
	}
	if _, err := os.Stat(filepath.Join(forkOutDir, "pr-review.json")); err != nil {
		t.Fatalf("expected pr-review.json in forkOutDir: %v", err)
	}
	if _, err := os.Stat(filepath.Join(forkOutDir, "pr-review-status.json")); err != nil {
		t.Fatalf("expected pr-review-status.json in forkOutDir: %v", err)
	}
	ghOutBytes, err := os.ReadFile(forkGHOut)
	if err != nil || !strings.Contains(string(ghOutBytes), "review_json="+filepath.Join(forkOutDir, "pr-review.json")) {
		t.Fatalf("expected review_json in GITHUB_OUTPUT, got:\n%s (err=%v)", string(ghOutBytes), err)
	}

	// 2. Same-repo PR: must post scrubbed inline PR review without leaking the secret token.
	sameOutDir := filepath.Join(tmp, "same-out")
	sameGHOut := filepath.Join(tmp, "same-gh-output")
	t.Setenv("GITHUB_OUTPUT", sameGHOut)
	_ = runPRGateAction([]string{
		"--mode", "advisory",
		"--review-mode", "manvi-review",
		"--repo", repoDir,
		"--workspace", repoDir,
		"--bin-dir", binDir,
		"--dcredact", fakeDCRedact,
		"--base", baseSHA,
		"--head", headSHA,
		"--out-dir", sameOutDir,
		"--github-repository", "o/r",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "100",
		"--pr-number", "7",
		"--github-api-base", srv.URL,
	})
	if len(reviewPosts) != 1 {
		t.Fatalf("same-repo PR reviewPosts = %d, want 1", len(reviewPosts))
	}
	if strings.Contains(reviewPosts[0].Body, secretToken) {
		t.Fatalf("review body leaked secret token: %s", reviewPosts[0].Body)
	}
	if len(reviewPosts[0].Comments) != 1 || strings.Contains(reviewPosts[0].Comments[0].Body, secretToken) {
		t.Fatalf("review comment leaked secret token or missing: %+v", reviewPosts[0].Comments)
	}
}

func TestRunManviReviewActionStripsGitHubTokens(t *testing.T) {
	tmp := t.TempDir()
	envFile := filepath.Join(tmp, "env.txt")
	fakeManvi := filepath.Join(tmp, "manvi")
	script := `#!/bin/sh
set -eu
printf 'GITHUB_TOKEN=%s\nGH_TOKEN=%s\n' "${GITHUB_TOKEN:-}" "${GH_TOKEN:-}" > "` + envFile + `"
cat <<'JSON'
{"summary":"ok","comments":[]}
JSON
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	t.Setenv("GITHUB_TOKEN", "ghs_must_not_leak_to_manvi")
	t.Setenv("GH_TOKEN", "ghp_must_not_leak_to_manvi")

	repoDir := filepath.Join(tmp, "repo")
	if err := os.MkdirAll(repoDir, 0o755); err != nil {
		t.Fatalf("mkdir repo: %v", err)
	}

	if _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
		ManviBin: fakeManvi,
		RepoRoot: repoDir,
		BaseSHA:  strings.Repeat("a", 40),
		HeadSHA:  strings.Repeat("b", 40),
		Timeout:  15 * time.Second,
	}); err != nil {
		t.Fatalf("runManviReviewAction: %v", err)
	}

	gotEnvBytes, err := os.ReadFile(envFile)
	if err != nil {
		t.Fatalf("read env file: %v", err)
	}
	gotEnv := string(gotEnvBytes)
	if gotEnv != "GITHUB_TOKEN=\nGH_TOKEN=\n" {
		t.Fatalf("expected GITHUB_TOKEN and GH_TOKEN to be stripped, got:\n%s", gotEnv)
	}
}

func TestRunPRGateActionManviReviewFailureWritesStatusArtifactAndPostsSeparateStatuses(t *testing.T) {
	type postedStatus struct {
		Context     string `json:"context"`
		State       string `json:"state"`
		Description string `json:"description"`
	}
	var statuses []postedStatus
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		switch {
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
			var st postedStatus
			if err := json.Unmarshal(body, &st); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			statuses = append(statuses, st)
			w.WriteHeader(http.StatusCreated)
		case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/comments"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[]`))
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/comments"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":101,"body":"ok"}`))
		default:
			w.WriteHeader(http.StatusOK)
		}
	}))
	defer srv.Close()

	repo, runGit := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	runGit("add", ".")
	runGit("commit", "-m", "head")
	headSHA := runGit("rev-parse", "HEAD")

	binDir := makeFakeBinDirForPRGateAction(t, baseSHA, headSHA, e2eCleanDCVerify)
	// Fake manvi that fails so static gate passes while manvi-review errors.
	fakeManvi := filepath.Join(binDir, "manvi")
	if err := os.WriteFile(fakeManvi, []byte("#!/bin/sh\necho 'provider timeout' >&2\nexit 1\n"), 0o755); err != nil {
		t.Fatalf("write failing manvi: %v", err)
	}

	outDir := filepath.Join(t.TempDir(), "out")
	ghOut := filepath.Join(t.TempDir(), "gh-output")
	t.Setenv("GITHUB_TOKEN", "test-token")
	t.Setenv("GITHUB_OUTPUT", ghOut)

	code := runPRGateAction([]string{
		"--mode", "enforce",
		"--review-mode", "manvi-review",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", binDir,
		"--base", baseSHA,
		"--head", headSHA,
		"--out-dir", outDir,
		"--github-repository", "o/r",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "100",
		"--pr-number", "7",
		"--github-api-base", srv.URL,
	})
	if code != prgate.ExitError {
		t.Fatalf("runPRGateAction exit code = %d, want %d", code, prgate.ExitError)
	}

	// Verify pr-review-status.json was written with status_state: "error".
	rsBytes, err := os.ReadFile(filepath.Join(outDir, "pr-review-status.json"))
	if err != nil {
		t.Fatalf("read pr-review-status.json: %v", err)
	}
	var rs prgate.PRReviewStatus
	if err := json.Unmarshal(rsBytes, &rs); err != nil {
		t.Fatalf("unmarshal pr-review-status.json: %v", err)
	}
	if rs.Schema != prgate.ReviewStatusSchemaVersion || rs.HeadSHA != headSHA || rs.Outcome != prgate.OutcomeError || rs.StatusState != "error" || rs.StatusDescription == "" {
		t.Fatalf("unexpected pr-review-status.json: %+v", rs)
	}

	// Verify devcouncil/pr-gate stayed success (accurate to static checks) while devcouncil/manvi-review posted error.
	if len(statuses) != 2 {
		t.Fatalf("statuses = %+v, want 2", statuses)
	}
	if statuses[0].Context != prgate.StatusContext || statuses[0].State != "success" {
		t.Fatalf("first status = %+v, want %s success", statuses[0], prgate.StatusContext)
	}
	if statuses[1].Context != prgate.ManviReviewStatusContext || statuses[1].State != "error" {
		t.Fatalf("second status = %+v, want %s error", statuses[1], prgate.ManviReviewStatusContext)
	}

	// Verify default gate-only mode never emits devcouncil/manvi-review or pr-review-status.json.
	statuses = nil
	gateOnlyOut := filepath.Join(t.TempDir(), "gate-only-out")
	code = runPRGateAction([]string{
		"--mode", "enforce",
		"--review-mode", "gate-only",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", binDir,
		"--base", baseSHA,
		"--head", headSHA,
		"--out-dir", gateOnlyOut,
		"--github-repository", "o/r",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "100",
		"--pr-number", "7",
		"--github-api-base", srv.URL,
	})
	if code != prgate.ExitPass {
		t.Fatalf("gate-only runPRGateAction exit code = %d, want %d", code, prgate.ExitPass)
	}
	if _, err := os.Stat(filepath.Join(gateOnlyOut, "pr-review-status.json")); !os.IsNotExist(err) {
		t.Fatalf("gate-only mode must not write pr-review-status.json, stat err=%v", err)
	}
	if len(statuses) != 1 || statuses[0].Context != prgate.StatusContext || statuses[0].State != "success" {
		t.Fatalf("gate-only statuses = %+v, want only %s success", statuses, prgate.StatusContext)
	}
}

func TestRunPRGatePostFailsClosedOnMissingOrInvalidDCRedact(t *testing.T) {
	headSHA := strings.Repeat("d", 40)
	baseSHA := strings.Repeat("e", 40)

	var apiCalls int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		apiCalls++
		w.WriteHeader(http.StatusOK)
	}))
	defer srv.Close()

	artDir := t.TempDir()
	metaBytes, err := prgate.MarshalMeta(prgate.PRMeta{
		Schema:     prgate.MetaSchemaVersion,
		PRNumber:   42,
		HeadSHA:    headSHA,
		BaseSHA:    baseSHA,
		HeadRepoID: 500,
		BaseRepoID: 100,
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(artDir, "pr-gate-meta.json"), metaBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	repBytes, _ := json.Marshal(map[string]any{
		"schema":             prgate.SchemaVersion,
		"head_sha":           headSHA,
		"outcome":            prgate.OutcomeSuccess,
		"should_post":        true,
		"status_state":       "success",
		"status_description": "devcouncil pr-gate: passed",
	})
	if err := os.WriteFile(filepath.Join(artDir, "pr-gate.json"), repBytes, 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(artDir, "pr-gate.md"), []byte(prgate.StickyMarker+"\npassed\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Untrusted dcredact inside artDir must be rejected.
	untrustedInArt := filepath.Join(artDir, "dcredact")
	if err := os.WriteFile(untrustedInArt, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	// Untrusted dcredact inside GITHUB_WORKSPACE must also be rejected.
	workspaceDir := t.TempDir()
	untrustedInWS := filepath.Join(workspaceDir, "dcredact")
	if err := os.WriteFile(untrustedInWS, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	t.Setenv("GITHUB_TOKEN", "test-token")
	t.Setenv("GITHUB_WORKSPACE", workspaceDir)

	cases := []struct {
		name     string
		dcredact string
	}{
		{name: "missing --dcredact", dcredact: ""},
		{name: "nonexistent --dcredact", dcredact: filepath.Join(t.TempDir(), "does-not-exist")},
		{name: "dcredact inside artifacts dir", dcredact: untrustedInArt},
		{name: "dcredact inside GITHUB_WORKSPACE", dcredact: untrustedInWS},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			apiCalls = 0
			args := []string{
				"--artifacts-dir", artDir,
				"--github-repository", "o/r",
				"--base-repo-id", "100",
				"--workflow-run-head-sha", headSHA,
				"--workflow-run-head-repo-id", "500",
				"--analysis-result", "success",
				"--github-api-base", srv.URL,
			}
			if tc.dcredact != "" {
				args = append(args, "--dcredact", tc.dcredact)
			}
			code := runPRGatePost(args)
			if code != prgate.ExitError {
				t.Fatalf("runPRGatePost exit code = %d, want %d", code, prgate.ExitError)
			}
			if apiCalls != 0 {
				t.Fatalf("runPRGatePost made %d GitHub API calls despite invalid --dcredact; must fail closed before posting", apiCalls)
			}
		})
	}
}

func TestPRGatePostWorkflowVerifiesDCRedactAndDocumentsBothStatuses(t *testing.T) {
	wfPath := filepath.Join("..", "..", "..", "..", ".github", "workflows", "pr-gate-post.yml")
	raw, err := os.ReadFile(wfPath)
	if err != nil {
		t.Fatalf("read pr-gate-post.yml: %v", err)
	}
	text := string(raw)
	for _, want := range []string{
		"devcouncil/pr-gate",
		"devcouncil/manvi-review",
		"dcredact_sha256",
		"EXPECTED_DCREDACT_SHA256",
		"pr-review-status.json",
		`pr-gate post --dcredact "$DCREDACT_PATH"`,
	} {
		if !strings.Contains(text, want) {
			t.Fatalf("pr-gate-post.yml missing expected entry %q", want)
		}
	}
}
