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
	dcredactBin := makeFakeDCRedactForPRGate(t)
	dcredactBytes, err := os.ReadFile(dcredactBin)
	if err != nil {
		t.Fatalf("read fake dcredact: %v", err)
	}
	if err := os.WriteFile(filepath.Join(binDir, "dcredact"), dcredactBytes, 0o755); err != nil {
		t.Fatalf("write dcredact: %v", err)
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
	dcredactBin := makeFakeDCRedactForPRGate(t)
	dcredactBytes, err := os.ReadFile(dcredactBin)
	if err != nil {
		t.Fatalf("read fake dcredact: %v", err)
	}
	if err := os.WriteFile(filepath.Join(binDir, "dcredact"), dcredactBytes, 0o755); err != nil {
		t.Fatalf("write dcredact: %v", err)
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
	// The action refuses to run without a dcredact in its binary directory.
	redactor, err := os.ReadFile(makeFakeDCRedactForPRGate(t))
	if err != nil {
		t.Fatalf("read fake dcredact: %v", err)
	}
	if err := os.WriteFile(filepath.Join(binDir, "dcredact"), redactor, 0o755); err != nil {
		t.Fatalf("write fake dcredact: %v", err)
	}

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	t.Setenv("GITHUB_TOKEN", "test-token")

	// 1. Fork PR: must write pr-review.json + review_json output, and perform ZERO GitHub write calls.
	forkOutDir := filepath.Join(tmp, "fork-out")
	forkGHOut := filepath.Join(tmp, "fork-gh-output")
	t.Setenv("GITHUB_OUTPUT", forkGHOut)
	_ = runPRGateAction([]string{
		"--mode", "advisory",
		"--review-mode", "manvi-review",
		"--repo", repoDir,
		"--workspace", repoDir,
		"--bin-dir", binDir,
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

func TestRunManviReviewActionStripsGitHubTokensFromEnv(t *testing.T) {
	t.Setenv("GITHUB_TOKEN", "ghs_secret_github_token_12345")
	t.Setenv("GH_TOKEN", "ghp_secret_gh_token_67890")

	tmp := t.TempDir()
	envFile := filepath.Join(tmp, "env.txt")
	fakeManvi := filepath.Join(tmp, "manvi")
	script := `#!/bin/sh
set -eu
{
  printf 'GITHUB_TOKEN=%s\n' "${GITHUB_TOKEN-__UNSET__}"
  printf 'GH_TOKEN=%s\n' "${GH_TOKEN-__UNSET__}"
} > "` + envFile + `"
printf '{"summary":"ok","comments":[]}\n'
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
	if err != nil {
		t.Fatalf("runManviReviewAction error: %v", err)
	}

	gotBytes, err := os.ReadFile(envFile)
	if err != nil {
		t.Fatalf("read env file: %v", err)
	}
	got := string(gotBytes)
	if !strings.Contains(got, "GITHUB_TOKEN=__UNSET__\n") {
		t.Fatalf("expected GITHUB_TOKEN to be stripped from manvi env, got:\n%s", got)
	}
	if !strings.Contains(got, "GH_TOKEN=__UNSET__\n") {
		t.Fatalf("expected GH_TOKEN to be stripped from manvi env, got:\n%s", got)
	}
}

func TestRunPRGateActionManviReviewErrorRewritesReportAndPostsErrorStatus(t *testing.T) {
	type statusPayload struct {
		State       string `json:"state"`
		Description string `json:"description"`
	}
	var statuses []statusPayload
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		switch {
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
			var p statusPayload
			_ = json.Unmarshal(body, &p)
			statuses = append(statuses, p)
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

	repoDir, git := setupPRGateRepo(t)
	writeRepoFile(t, repoDir, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	writeRepoFile(t, repoDir, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	headSHA := git("rev-parse", "HEAD")

	binDir := makeFakeBinDirForPRGateAction(t, baseSHA, headSHA, e2eCleanDCVerify)
	// Failing manvi binary.
	if err := os.WriteFile(filepath.Join(binDir, "manvi"), []byte("#!/bin/sh\necho 'manvi crashed' >&2\nexit 1\n"), 0o755); err != nil {
		t.Fatalf("write failing manvi: %v", err)
	}

	tmp := t.TempDir()
	outDir := filepath.Join(tmp, "out")
	ghOut := filepath.Join(tmp, "gh-output")
	t.Setenv("GITHUB_TOKEN", "test-token")
	t.Setenv("GITHUB_OUTPUT", ghOut)

	exitCode := runPRGateAction([]string{
		"--mode", "enforce",
		"--review-mode", "manvi-review",
		"--repo", repoDir,
		"--workspace", repoDir,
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
	if exitCode != prgate.ExitError {
		t.Fatalf("exitCode = %d, want %d", exitCode, prgate.ExitError)
	}

	reportBytes, err := os.ReadFile(filepath.Join(outDir, "pr-gate.json"))
	if err != nil {
		t.Fatalf("read pr-gate.json: %v", err)
	}
	var rep struct {
		Outcome           string `json:"outcome"`
		StatusState       string `json:"status_state"`
		StatusDescription string `json:"status_description"`
	}
	if err := json.Unmarshal(reportBytes, &rep); err != nil {
		t.Fatalf("unmarshal pr-gate.json: %v", err)
	}
	if rep.StatusState != "error" || rep.Outcome != prgate.OutcomeError {
		t.Fatalf("pr-gate.json = %+v, want outcome=error status_state=error", rep)
	}
	if !strings.Contains(rep.StatusDescription, "manvi review failed") {
		t.Fatalf("pr-gate.json status_description = %q, want manvi review failed", rep.StatusDescription)
	}

	ghOutBytes, err := os.ReadFile(ghOut)
	if err != nil {
		t.Fatalf("read GITHUB_OUTPUT: %v", err)
	}
	ghOutStr := string(ghOutBytes)
	for _, want := range []string{"outcome=error\n", "status_state=error\n", "exit_code=2\n"} {
		if !strings.Contains(ghOutStr, want) {
			t.Fatalf("GITHUB_OUTPUT missing %q; got:\n%s", want, ghOutStr)
		}
	}

	if len(statuses) != 1 || statuses[0].State != "error" {
		t.Fatalf("expected single error commit status (never success), got %+v", statuses)
	}
}

func TestRunPRGateActionSameRepoReviewAPIErrorFailsClosed(t *testing.T) {
	var callOrder []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		switch {
		case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/comments"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[]`))
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/comments"):
			callOrder = append(callOrder, "comment")
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":101,"body":"ok"}`))
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/reviews"):
			callOrder = append(callOrder, "review")
			w.WriteHeader(http.StatusUnprocessableEntity)
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
			var p struct {
				State string `json:"state"`
			}
			_ = json.Unmarshal(body, &p)
			callOrder = append(callOrder, "status:"+p.State)
			w.WriteHeader(http.StatusCreated)
		default:
			w.WriteHeader(http.StatusOK)
		}
	}))
	defer srv.Close()

	repoDir, git := setupPRGateRepo(t)
	writeRepoFile(t, repoDir, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	writeRepoFile(t, repoDir, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	headSHA := git("rev-parse", "HEAD")

	binDir := makeFakeBinDirForPRGateAction(t, baseSHA, headSHA, e2eCleanDCVerify)
	manviScript := `#!/bin/sh
printf '{"reviewed_head_sha":"` + headSHA + `","summary":"Review summary","comments":[{"path":"app.go","line":2,"body":"Check return value"}]}\n'
`
	if err := os.WriteFile(filepath.Join(binDir, "manvi"), []byte(manviScript), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	tmp := t.TempDir()
	t.Setenv("GITHUB_TOKEN", "test-token")
	t.Setenv("GITHUB_OUTPUT", filepath.Join(tmp, "gh-output"))

	exitCode := runPRGateAction([]string{
		"--mode", "enforce",
		"--review-mode", "manvi-review",
		"--repo", repoDir,
		"--workspace", repoDir,
		"--bin-dir", binDir,
		"--base", baseSHA,
		"--head", headSHA,
		"--out-dir", filepath.Join(tmp, "out"),
		"--github-repository", "o/r",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "100",
		"--pr-number", "7",
		"--github-api-base", srv.URL,
	})
	if exitCode != prgate.ExitError {
		t.Fatalf("exitCode = %d, want %d", exitCode, prgate.ExitError)
	}
	if strings.Join(callOrder, ",") != "comment,review,status:error" {
		t.Fatalf("callOrder = %v, want [comment review status:error]", callOrder)
	}
}

func TestRunPRGatePostRequiresValidExternalDCRedact(t *testing.T) {
	headSHA := strings.Repeat("d", 40)
	baseSHA := strings.Repeat("e", 40)

	var requests int
	var callOrder []string
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		requests++
		body, _ := io.ReadAll(r.Body)
		switch {
		case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/pulls/7"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"number":7,"state":"open","head":{"sha":"` + headSHA + `","repo":{"id":500}},"base":{"sha":"` + baseSHA + `","repo":{"id":100}}}`))
		case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/comments"):
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`[]`))
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/comments"):
			callOrder = append(callOrder, "comment")
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":101,"body":"ok"}`))
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/reviews"):
			callOrder = append(callOrder, "review")
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":102}`))
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
			var p struct {
				State string `json:"state"`
			}
			_ = json.Unmarshal(body, &p)
			callOrder = append(callOrder, "status:"+p.State)
			w.WriteHeader(http.StatusCreated)
		default:
			w.WriteHeader(http.StatusOK)
		}
	}))
	defer srv.Close()

	tmp := t.TempDir()
	artDir := filepath.Join(tmp, "artifacts")
	wsDir := filepath.Join(tmp, "workspace")
	if err := os.MkdirAll(artDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(wsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	metaBytes, _ := prgate.MarshalMeta(prgate.PRMeta{
		Schema:     prgate.MetaSchemaVersion,
		PRNumber:   7,
		HeadSHA:    headSHA,
		BaseSHA:    baseSHA,
		HeadRepoID: 500,
		BaseRepoID: 100,
	})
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
	if err := os.WriteFile(filepath.Join(artDir, "pr-gate.md"), []byte(prgate.StickyMarker+"\n### DevCouncil PR Gate: Passed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	revBytes, _ := json.Marshal(map[string]any{
		"reviewed_head_sha": headSHA,
		"summary":           "Looks good",
	})
	if err := os.WriteFile(filepath.Join(artDir, "pr-review.json"), revBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	wsDcredact := filepath.Join(wsDir, "dcredact")
	if err := os.WriteFile(wsDcredact, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	t.Setenv("GITHUB_TOKEN", "test-token")
	t.Setenv("GITHUB_WORKSPACE", wsDir)
	t.Setenv("DCREDACT_PATH", "")

	baseArgs := []string{
		"--artifacts-dir", artDir,
		"--github-repository", "o/r",
		"--base-repo-id", "100",
		"--workflow-run-head-sha", headSHA,
		"--workflow-run-head-repo-id", "500",
		"--analysis-result", "success",
		"--github-api-base", srv.URL,
	}

	for _, tc := range []struct {
		name      string
		extraArgs []string
	}{
		{name: "missing --dcredact"},
		{name: "nonexistent --dcredact", extraArgs: []string{"--dcredact", filepath.Join(tmp, "missing-dcredact")}},
		{name: "workspace-local --dcredact", extraArgs: []string{"--dcredact", wsDcredact}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			requests = 0
			args := append(append([]string{}, baseArgs...), tc.extraArgs...)
			if code := runPRGatePost(args); code != prgate.ExitError {
				t.Fatalf("runPRGatePost exit code = %d, want %d", code, prgate.ExitError)
			}
			if requests != 0 {
				t.Fatalf("expected zero GitHub API requests on invalid --dcredact, got %d", requests)
			}
		})
	}

	// Happy path with valid external dcredact.
	validDcredact := makeFakeDCRedactForPRGate(t)
	callOrder = nil
	args := append(append([]string{}, baseArgs...), "--dcredact", validDcredact)
	if code := runPRGatePost(args); code != 0 {
		t.Fatalf("runPRGatePost with valid --dcredact exit code = %d, want 0", code)
	}
	if strings.Join(callOrder, ",") != "comment,review,status:success" {
		t.Fatalf("callOrder = %v, want [comment review status:success]", callOrder)
	}
}
