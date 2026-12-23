package main

import (
	"context"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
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

	req, raw, exitCode, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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
	if exitCode != manviReviewExitOK {
		t.Fatalf("manvi exit code = %d, want %d", exitCode, manviReviewExitOK)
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

	_, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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

func TestRunManviReviewActionHandlesExitCodesAndScrubs(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	secretToken := "ghp_" + "1111222233" + "abcdefghijklmnopqrstuvwxyz"

	dcrBin := makeFakeDCRedactForPRGate(t)
	scrubber, err := redact.ResolveStrict(redact.StrictOptions{
		Root:         t.TempDir(),
		ExplicitPath: dcrBin,
	})
	if err != nil {
		t.Fatalf("ResolveStrict: %v", err)
	}

	for _, tc := range []struct {
		name     string
		exitCode int
		verdict  string
		wantErr  bool
	}{
		{name: "exit10_changes_required", exitCode: 10, verdict: "changes_required", wantErr: false},
		{name: "exit11_needs_review", exitCode: 11, verdict: "needs_review", wantErr: false},
		{name: "exit2_unexpected", exitCode: 2, verdict: "error", wantErr: true},
		{name: "exit5_unexpected", exitCode: 5, verdict: "error", wantErr: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tmp := t.TempDir()
			fakeManvi := filepath.Join(tmp, "manvi")
			writeFakeManviReviewScript(t, fakeManvi, headSHA, secretToken, tc.verdict, "Review summary", tc.exitCode)

			req, raw, gotExit, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
				ManviBin: fakeManvi,
				Scrubber: scrubber,
				RepoRoot: tmp,
				BaseSHA:  baseSHA,
				HeadSHA:  headSHA,
				Timeout:  15 * time.Second,
			})
			if tc.wantErr {
				if err == nil {
					t.Fatalf("expected error for manvi exit %d, got nil", tc.exitCode)
				}
				return
			}
			if err != nil {
				t.Fatalf("unexpected error for manvi exit %d: %v", tc.exitCode, err)
			}
			if gotExit != tc.exitCode {
				t.Fatalf("gotExit = %d, want %d", gotExit, tc.exitCode)
			}
			if req == nil || len(raw) == 0 {
				t.Fatalf("expected non-nil req and non-empty raw bytes")
			}
			if strings.Contains(string(raw), secretToken) {
				t.Fatalf("returned raw bytes leaked secret token: %s", string(raw))
			}
			if strings.Contains(req.Body, secretToken) || len(req.Comments) != 1 || strings.Contains(req.Comments[0].Body, secretToken) {
				t.Fatalf("parsed request leaked secret token or missing comment: %+v", req)
			}
			var decoded map[string]any
			if err := json.Unmarshal(raw, &decoded); err != nil {
				t.Fatalf("invalid scrubbed JSON: %v", err)
			}
			if gotHead, _ := decoded["reviewed_head_sha"].(string); gotHead != headSHA {
				t.Fatalf("reviewed_head_sha = %q, want %q", gotHead, headSHA)
			}
		})
	}

	t.Run("scrubber_failure_fails_closed", func(t *testing.T) {
		tmp := t.TempDir()
		fakeManvi := filepath.Join(tmp, "manvi")
		failMarker := "FAIL_SCRUB_NOW"
		writeFakeManviReviewScript(t, fakeManvi, headSHA, secretToken, "changes_required", failMarker, 10)
		badDCR := makeFailOnMarkerDCRedact(t, failMarker)
		badScrubber, err := redact.ResolveStrict(redact.StrictOptions{
			Root:         t.TempDir(),
			ExplicitPath: badDCR,
		})
		if err != nil {
			t.Fatalf("ResolveStrict badDCR: %v", err)
		}
		req, raw, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
			ManviBin: fakeManvi,
			Scrubber: badScrubber,
			RepoRoot: tmp,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
			Timeout:  15 * time.Second,
		})
		if err == nil {
			t.Fatalf("expected error when dcredact scrubbing fails, got req=%+v raw=%s", req, string(raw))
		}
	})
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
	dcredactBin := makeFakeDCRedactForPRGate(t)
	dcredactBytes, err := os.ReadFile(dcredactBin)
	if err != nil {
		t.Fatalf("read fake dcredact: %v", err)
	}
	if err := os.WriteFile(filepath.Join(binDir, "dcredact"), dcredactBytes, 0o755); err != nil {
		t.Fatalf("write dcredact: %v", err)
	}
	fakeManvi := filepath.Join(binDir, "manvi")
	secretToken := "ghp_" + "1234567890" + "abcdefghijklmnopqrstuvwxyz"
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

	fakeDCRedact := dcredactBin

	// 1. Fork PR: must write scrubbed pr-review.json + pr-review-status.json + review_json output, and perform ZERO GitHub write calls.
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
	forkReviewBytes, err := os.ReadFile(filepath.Join(forkOutDir, "pr-review.json"))
	if err != nil {
		t.Fatalf("expected pr-review.json in forkOutDir: %v", err)
	}
	if _, err := os.Stat(filepath.Join(forkOutDir, "pr-review-status.json")); err != nil {
		t.Fatalf("expected pr-review-status.json in forkOutDir: %v", err)
	}
	if strings.Contains(string(forkReviewBytes), secretToken) {
		t.Fatalf("fork pr-review.json on disk leaked secret token: %s", string(forkReviewBytes))
	}
	ghOutBytes, err := os.ReadFile(forkGHOut)
	if err != nil || !strings.Contains(string(ghOutBytes), "review_json="+filepath.Join(forkOutDir, "pr-review.json")) {
		t.Fatalf("expected review_json in GITHUB_OUTPUT, got:\n%s (err=%v)", string(ghOutBytes), err)
	}

	// 2. Same-repo PR: must write scrubbed pr-review.json and post scrubbed inline PR review without leaking the secret token.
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
	sameReviewBytes, err := os.ReadFile(filepath.Join(sameOutDir, "pr-review.json"))
	if err != nil {
		t.Fatalf("expected pr-review.json in sameOutDir: %v", err)
	}
	if strings.Contains(string(sameReviewBytes), secretToken) {
		t.Fatalf("same-repo pr-review.json on disk leaked secret token: %s", string(sameReviewBytes))
	}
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

	_, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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
				Context string `json:"context"`
				State   string `json:"state"`
			}
			_ = json.Unmarshal(body, &p)
			callOrder = append(callOrder, "status:"+p.Context+":"+p.State)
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
	wantOrder := "comment,status:" + prgate.StatusContext + ":success,review,status:" + prgate.ManviReviewStatusContext + ":error"
	if strings.Join(callOrder, ",") != wantOrder {
		t.Fatalf("callOrder = %v, want %s", callOrder, wantOrder)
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
				Context string `json:"context"`
				State   string `json:"state"`
			}
			_ = json.Unmarshal(body, &p)
			callOrder = append(callOrder, "status:"+p.Context+":"+p.State)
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
	metaBytes, err := prgate.MarshalMeta(prgate.PRMeta{
		Schema:     prgate.MetaSchemaVersion,
		PRNumber:   7,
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

	artDcredact := filepath.Join(artDir, "dcredact")
	if err := os.WriteFile(artDcredact, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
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
		{name: "artifacts-dir --dcredact", extraArgs: []string{"--dcredact", artDcredact}},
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
	wantOrder := "comment,status:" + prgate.StatusContext + ":success,review,status:" + prgate.ManviReviewStatusContext + ":success"
	if strings.Join(callOrder, ",") != wantOrder {
		t.Fatalf("callOrder = %v, want %s", callOrder, wantOrder)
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

func makeFailOnMarkerDCRedact(t *testing.T, failMarker string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	pyPath, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 required for fake dcredact script")
	}
	bin := filepath.Join(t.TempDir(), "dcredact")
	script := "#!/bin/sh\nexec " + pyPath + ` -c '
import json, sys
if len(sys.argv) > 1 and sys.argv[1] == "health":
    print(json.dumps({"ok": True, "id": "dcredact", "component": "dc-redact", "version": "0.2.5", "schema_version": 1, "limits": {"max_request_bytes": 8388608, "max_text_bytes": 1048576}}))
    sys.exit(0)
req = json.loads(sys.stdin.read())
t = req["text"]
marker = sys.argv[1] if len(sys.argv) > 1 else ""
if marker and marker in t:
    sys.stderr.write("simulated dcredact failure\n")
    sys.exit(1)
n = len(t.encode("utf-8"))
print(json.dumps({"ok": True, "id": "dcredact", "component": "dc-redact", "schema_version": 1, "redaction_ran": True, "text": t, "redacted_lines": 0, "redacted_spans": 0, "kinds": [], "input_bytes": n, "output_bytes": n}))
' ` + failMarker + "\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func writeFakeManviReviewScript(t *testing.T, path, headSHA, secretToken, verdict, summary string, exitCode int) {
	t.Helper()
	script := "#!/bin/sh\ncat <<'JSON'\n" +
		`{"reviewed_head_sha":"` + headSHA + `","verdict":"` + verdict + `","summary":"` + summary + ` ` + secretToken + `","comments":[{"path":"app.go","line":2,"body":"Check token ` + secretToken + `","severity":"warning"}]}` +
		"\nJSON\nexit " + string(rune('0'+exitCode/10)) + string(rune('0'+exitCode%10)) + "\n"
	if exitCode < 10 {
		script = "#!/bin/sh\ncat <<'JSON'\n" +
			`{"reviewed_head_sha":"` + headSHA + `","verdict":"` + verdict + `","summary":"` + summary + ` ` + secretToken + `","comments":[{"path":"app.go","line":2,"body":"Check token ` + secretToken + `","severity":"warning"}]}` +
			"\nJSON\nexit " + string(rune('0'+exitCode)) + "\n"
	}
	if err := os.WriteFile(path, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}
}

func TestRunPRGateActionManviReviewExitCodes10And11AdvisoryAndEnforce(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	headSHA := git("rev-parse", "HEAD")

	binDir := makeFakeBinDirForPRGateAction(t, baseSHA, headSHA, e2eCleanDCVerify)
	fakeManvi := filepath.Join(binDir, "manvi")
	secretToken := "ghp_" + "9876543210" + "zyxwvutsrqponmlkjihgfedcba"
	t.Setenv("GITHUB_TOKEN", "test-token")

	type commitStatus struct {
		Context     string `json:"context"`
		State       string `json:"state"`
		Description string `json:"description"`
	}
	var statuses []commitStatus
	var reviewPosts []prgate.PullRequestReviewRequest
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
			_, _ = w.Write([]byte(`{"id":99}`))
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
			var s commitStatus
			if err := json.Unmarshal(body, &s); err != nil {
				http.Error(w, err.Error(), http.StatusBadRequest)
				return
			}
			statuses = append(statuses, s)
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

	tests := []struct {
		name           string
		mode           string
		manviExit      int
		verdict        string
		summary        string
		fork           bool
		wantExitCode   int
		wantOutcome    string
		wantReviewPost bool
		wantWarning    bool
	}{
		{
			name:           "advisory_exit10_same_repo",
			mode:           "advisory",
			manviExit:      10,
			verdict:        "changes_required",
			summary:        "Blocking finding",
			fork:           false,
			wantExitCode:   prgate.ExitPass,
			wantOutcome:    prgate.OutcomeSuccess,
			wantReviewPost: true,
		},
		{
			name:           "advisory_exit10_fork",
			mode:           "advisory",
			manviExit:      10,
			verdict:        "changes_required",
			summary:        "Blocking finding on fork",
			fork:           true,
			wantExitCode:   prgate.ExitPass,
			wantOutcome:    prgate.OutcomeSuccess,
			wantReviewPost: false,
		},
		{
			name:           "advisory_exit11_same_repo",
			mode:           "advisory",
			manviExit:      11,
			verdict:        "needs_review",
			summary:        "Coverage gap found",
			fork:           false,
			wantExitCode:   prgate.ExitPass,
			wantOutcome:    prgate.OutcomeSuccess,
			wantReviewPost: true,
			wantWarning:    true,
		},
		{
			name:           "enforce_exit10_same_repo",
			mode:           "enforce",
			manviExit:      10,
			verdict:        "changes_required",
			summary:        "Blocking finding in enforce",
			fork:           false,
			wantExitCode:   prgate.ExitFail,
			wantOutcome:    prgate.OutcomeFailure,
			wantReviewPost: true,
		},
		{
			name:           "enforce_exit11_same_repo",
			mode:           "enforce",
			manviExit:      11,
			verdict:        "needs_review",
			summary:        "Coverage gap in enforce",
			fork:           false,
			wantExitCode:   prgate.ExitFail,
			wantOutcome:    prgate.OutcomeFailure,
			wantReviewPost: true,
			wantWarning:    true,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			reviewPosts, statuses = nil, nil
			writeFakeManviReviewScript(t, fakeManvi, headSHA, secretToken, tc.verdict, tc.summary, tc.manviExit)

			outDir := filepath.Join(t.TempDir(), "out")
			ghOut := filepath.Join(t.TempDir(), "gh-output")
			t.Setenv("GITHUB_OUTPUT", ghOut)

			headRepoID := "100"
			if tc.fork {
				headRepoID = "999"
			}

			stdoutPipeR, stdoutPipeW, err := os.Pipe()
			if err != nil {
				t.Fatal(err)
			}
			origStdout := os.Stdout
			os.Stdout = stdoutPipeW
			code := runPRGateAction([]string{
				"--mode", tc.mode,
				"--review-mode", "manvi-review",
				"--repo", repo,
				"--workspace", repo,
				"--bin-dir", binDir,
				"--base", baseSHA,
				"--head", headSHA,
				"--out-dir", outDir,
				"--github-repository", "o/r",
				"--github-repo-id", "100",
				"--pr-head-repo-id", headRepoID,
				"--pr-number", "7",
				"--github-api-base", srv.URL,
			})
			_ = stdoutPipeW.Close()
			os.Stdout = origStdout
			stdoutBytes, _ := io.ReadAll(stdoutPipeR)
			_ = stdoutPipeR.Close()

			if code != tc.wantExitCode {
				t.Fatalf("runPRGateAction exit = %d, want %d\nstdout=%s", code, tc.wantExitCode, string(stdoutBytes))
			}

			reportBytes, err := os.ReadFile(filepath.Join(outDir, "pr-gate.json"))
			if err != nil {
				t.Fatalf("read pr-gate.json: %v", err)
			}
			var report struct {
				Outcome           string `json:"outcome"`
				ExitCode          int    `json:"exit_code"`
				StatusState       string `json:"status_state"`
				StatusDescription string `json:"status_description"`
			}
			if err := json.Unmarshal(reportBytes, &report); err != nil {
				t.Fatalf("decode pr-gate.json: %v", err)
			}
			if report.Outcome != prgate.OutcomeSuccess || report.ExitCode != prgate.ExitPass || report.StatusState != "success" {
				t.Fatalf("pr-gate.json = %+v, want static gate success (exit 0)", report)
			}

			reviewStatusBytes, err := os.ReadFile(filepath.Join(outDir, "pr-review-status.json"))
			if err != nil {
				t.Fatalf("read pr-review-status.json: %v", err)
			}
			var reviewStatus prgate.PRReviewStatus
			if err := json.Unmarshal(reviewStatusBytes, &reviewStatus); err != nil {
				t.Fatalf("decode pr-review-status.json: %v", err)
			}
			if reviewStatus.Outcome != tc.wantOutcome || reviewStatus.StatusState != tc.wantOutcome {
				t.Fatalf("pr-review-status.json = %+v, want outcome and status %q", reviewStatus, tc.wantOutcome)
			}
			if !strings.Contains(reviewStatus.StatusDescription, "manvi review") {
				t.Fatalf("review status description %q does not name the review", reviewStatus.StatusDescription)
			}
			if tc.fork {
				if len(statuses) != 0 {
					t.Fatalf("fork PR posted statuses %+v", statuses)
				}
			} else {
				wantGate := commitStatus{Context: prgate.StatusContext, State: report.StatusState, Description: report.StatusDescription}
				wantReview := commitStatus{Context: prgate.ManviReviewStatusContext, State: reviewStatus.StatusState, Description: reviewStatus.StatusDescription}
				if len(statuses) != 2 || statuses[0] != wantGate || statuses[1] != wantReview {
					t.Fatalf("posted statuses %+v, want [%+v, %+v]", statuses, wantGate, wantReview)
				}
			}

			reviewPath := filepath.Join(outDir, "pr-review.json")
			reviewBytes, err := os.ReadFile(reviewPath)
			if err != nil {
				t.Fatalf("expected pr-review.json to exist: %v", err)
			}
			if strings.Contains(string(reviewBytes), secretToken) {
				t.Fatalf("pr-review.json on disk leaked secret token: %s", string(reviewBytes))
			}
			var decoded map[string]any
			if err := json.Unmarshal(reviewBytes, &decoded); err != nil {
				t.Fatalf("pr-review.json is not valid JSON: %v\n%s", err, string(reviewBytes))
			}
			if gotHead, _ := decoded["reviewed_head_sha"].(string); gotHead != headSHA {
				t.Fatalf("reviewed_head_sha = %q, want %q", gotHead, headSHA)
			}

			ghOutBytes, err := os.ReadFile(ghOut)
			if err != nil {
				t.Fatalf("read GITHUB_OUTPUT: %v", err)
			}
			ghOutStr := string(ghOutBytes)
			if !strings.Contains(ghOutStr, "review_json="+reviewPath+"\n") {
				t.Fatalf("expected review_json=%s in GITHUB_OUTPUT, got:\n%s", reviewPath, ghOutStr)
			}
			if !strings.Contains(ghOutStr, "outcome="+tc.wantOutcome+"\n") {
				t.Fatalf("expected outcome=%s in GITHUB_OUTPUT, got:\n%s", tc.wantOutcome, ghOutStr)
			}
			if !strings.Contains(ghOutStr, "exit_code="+string(rune('0'+tc.wantExitCode))+"\n") {
				t.Fatalf("expected exit_code=%d in GITHUB_OUTPUT, got:\n%s", tc.wantExitCode, ghOutStr)
			}

			if tc.wantReviewPost {
				if len(reviewPosts) != 1 {
					t.Fatalf("reviewPosts = %d, want 1", len(reviewPosts))
				}
				if strings.Contains(reviewPosts[0].Body, secretToken) {
					t.Fatalf("posted review body leaked secret token: %s", reviewPosts[0].Body)
				}
				if len(reviewPosts[0].Comments) != 1 || strings.Contains(reviewPosts[0].Comments[0].Body, secretToken) {
					t.Fatalf("posted review comments leaked secret or missing: %+v", reviewPosts[0].Comments)
				}
			} else if len(reviewPosts) != 0 {
				t.Fatalf("fork PR posted %d reviews, want 0", len(reviewPosts))
			}

			if tc.wantWarning && !strings.Contains(string(stdoutBytes), "needs_review") {
				t.Fatalf("expected needs_review warning annotation on stdout, got:\n%s", string(stdoutBytes))
			}
		})
	}
}

func TestRunPRGateActionManviReviewUnexpectedExitAndDCRedactFailureFailClosed(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	baseSHA := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	headSHA := git("rev-parse", "HEAD")

	secretToken := "ghp_" + "5555555555" + "abcdefghijklmnopqrstuvwxyz"
	t.Setenv("GITHUB_TOKEN", "test-token")

	var reviewPosts int
	srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/reviews"):
			reviewPosts++
			w.Header().Set("Content-Type", "application/json")
			_, _ = w.Write([]byte(`{"id":99}`))
		case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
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

	// 1. Unexpected manvi exit codes (2 and 5) fail closed with exit 2 and no pr-review.json.
	for _, unexpectedExit := range []int{2, 5} {
		t.Run("unexpected_exit_"+string(rune('0'+unexpectedExit)), func(t *testing.T) {
			reviewPosts = 0
			binDir := makeFakeBinDirForPRGateAction(t, baseSHA, headSHA, e2eCleanDCVerify)
			writeFakeManviReviewScript(t, filepath.Join(binDir, "manvi"), headSHA, secretToken, "error", "crash", unexpectedExit)

			outDir := filepath.Join(t.TempDir(), "out")
			ghOut := filepath.Join(t.TempDir(), "gh-output")
			t.Setenv("GITHUB_OUTPUT", ghOut)

			code := runPRGateAction([]string{
				"--mode", "advisory",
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
				t.Fatalf("unexpected manvi exit %d: got gate exit %d, want %d", unexpectedExit, code, prgate.ExitError)
			}
			if _, err := os.Stat(filepath.Join(outDir, "pr-review.json")); !os.IsNotExist(err) {
				t.Fatalf("pr-review.json must not exist on unexpected manvi exit %d", unexpectedExit)
			}
			ghOutBytes, err := os.ReadFile(ghOut)
			if err != nil {
				t.Fatalf("read GITHUB_OUTPUT: %v", err)
			}
			ghOutStr := string(ghOutBytes)
			if !strings.Contains(ghOutStr, "outcome=error\n") || !strings.Contains(ghOutStr, "exit_code=2\n") || !strings.Contains(ghOutStr, "review_json=\n") {
				t.Fatalf("expected outcome=error, exit_code=2, empty review_json; got:\n%s", ghOutStr)
			}
			if reviewPosts != 0 {
				t.Fatalf("reviewPosts = %d, want 0", reviewPosts)
			}
		})
	}

	// 2. dcredact failure while scrubbing pr-review.json fails closed with exit 2 and no pr-review.json.
	t.Run("dcredact_failure_fails_closed", func(t *testing.T) {
		reviewPosts = 0
		binDir := makeFakeBinDirForPRGateAction(t, baseSHA, headSHA, e2eCleanDCVerify)
		failMarker := "TRIGGER_DCREDACT_REVIEW_FAIL"
		dcrBytes, err := os.ReadFile(makeFailOnMarkerDCRedact(t, failMarker))
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(binDir, "dcredact"), dcrBytes, 0o755); err != nil {
			t.Fatal(err)
		}
		writeFakeManviReviewScript(t, filepath.Join(binDir, "manvi"), headSHA, secretToken, "changes_required", failMarker, 0)

		outDir := filepath.Join(t.TempDir(), "out")
		ghOut := filepath.Join(t.TempDir(), "gh-output")
		t.Setenv("GITHUB_OUTPUT", ghOut)

		code := runPRGateAction([]string{
			"--mode", "advisory",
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
			t.Fatalf("dcredact failure: got gate exit %d, want %d", code, prgate.ExitError)
		}
		if _, err := os.Stat(filepath.Join(outDir, "pr-review.json")); !os.IsNotExist(err) {
			t.Fatalf("pr-review.json must not exist when dcredact scrubbing fails")
		}
		ghOutBytes, err := os.ReadFile(ghOut)
		if err != nil {
			t.Fatalf("read GITHUB_OUTPUT: %v", err)
		}
		ghOutStr := string(ghOutBytes)
		if !strings.Contains(ghOutStr, "outcome=error\n") || !strings.Contains(ghOutStr, "exit_code=2\n") || !strings.Contains(ghOutStr, "review_json=\n") {
			t.Fatalf("expected outcome=error, exit_code=2, empty review_json; got:\n%s", ghOutStr)
		}
		if reviewPosts != 0 {
			t.Fatalf("reviewPosts = %d, want 0", reviewPosts)
		}
	})
}
