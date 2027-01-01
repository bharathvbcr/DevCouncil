package main

import (
	"bytes"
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
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestRunManviReviewActionInvokesRefreshDevMapIndexAndBoundsOutput(t *testing.T) {
	testsupport.RequireShellFakes(t)
	tmp := t.TempDir()
	argsFile := filepath.Join(tmp, "args.txt")
	envFile := filepath.Join(tmp, "env.txt")
	fakeManvi := filepath.Join(tmp, "manvi")
	script := oldManviCLI + `set -eu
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

	req, raw, _, exitCode, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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
	testsupport.RequireShellFakes(t)
	tmp := t.TempDir()
	fakeManvi := filepath.Join(tmp, "manvi")
	// Emit slightly over MaxReviewArtifactBytes (2 MiB).
	script := oldManviCLI + `dd if=/dev/zero bs=1024 count=2100 2>/dev/null | tr '\0' 'a'
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	_, _, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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

// Rewriting the review as pr-review.json must not take one that Manvi was allowed
// to send over the size limit.
func TestRunManviReviewActionKeepsAReviewNearTheSizeLimit(t *testing.T) {
	testsupport.RequireShellFakes(t)
	for name, finding := range map[string]string{
		"many small findings": `{"id":"f","severity":"nit","tags":[1,2,3,4]}`,
		"HTML characters":     `{"id":"f","summary":"` + strings.Repeat("<&>", 100) + `"}`,
	} {
		t.Run(name, func(t *testing.T) {
			tmp := t.TempDir()
			count := int(prgate.MaxReviewArtifactBytes)*9/10/(len(finding)+1) - 1
			review := `{"summary":"S","review_record":{"findings":[` + strings.Repeat(finding+",", count) + finding + `]}}`
			if err := os.WriteFile(filepath.Join(tmp, "review.json"), []byte(review), 0o644); err != nil {
				t.Fatal(err)
			}
			fakeManvi := filepath.Join(tmp, "manvi")
			if err := os.WriteFile(fakeManvi, []byte(oldManviCLI+"cat '"+filepath.Join(tmp, "review.json")+"'\n"), 0o755); err != nil {
				t.Fatal(err)
			}
			_, raw, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
				ManviBin: fakeManvi, RepoRoot: tmp, BaseSHA: strings.Repeat("a", 40), HeadSHA: strings.Repeat("b", 40), Timeout: time.Minute,
			})
			if err != nil {
				t.Fatalf("a review of %d bytes: %v", len(review), err)
			}
			if got := bytes.Count(raw, []byte(`"id":"f"`)); got != count+1 {
				t.Fatalf("pr-review.json has %d findings, want %d", got, count+1)
			}
		})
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

			req, raw, _, gotExit, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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
			if gotSchema, _ := decoded["schema"].(string); gotSchema != prgate.ReviewSchemaVersion {
				t.Fatalf("schema = %q, want %q", gotSchema, prgate.ReviewSchemaVersion)
			}
			if gotHead, _ := decoded["head_sha"].(string); gotHead != headSHA {
				t.Fatalf("head_sha = %q, want %q", gotHead, headSHA)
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
		req, raw, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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
	req, ok := prgate.BoundPullRequestReview(prgate.PullRequestReviewRequest{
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

// TestPRGateReviewOmissionNoteSurvivesTheBodyClamp has more comments than are
// posted and a summary longer than the body cap, which is cut at its end.
func TestPRGateReviewOmissionNoteSurvivesTheBodyClamp(t *testing.T) {
	comments := make([]prgate.PullRequestReviewComment, 80)
	for i := range comments {
		comments[i] = prgate.PullRequestReviewComment{Path: "pkg/ok.go", Line: i + 1, Body: "comment body"}
	}
	req, ok := prgate.BoundPullRequestReview(prgate.PullRequestReviewRequest{
		CommitID: strings.Repeat("c", 40),
		Body:     strings.Repeat("summary ", 70_000/8),
		Comments: comments,
	})
	if !ok {
		t.Fatal("expected ok=true")
	}
	posted, err := prgate.ScrubPullRequestReviewRequest(t.Context(), req, nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(posted.Body) > prgate.MaxPullRequestReviewBodyBytes || !strings.HasSuffix(posted.Body, "_(truncated)_") {
		t.Fatalf("body was not clamped: %d bytes", len(posted.Body))
	}
	if !strings.Contains(posted.Body, "30 additional review comment(s) were omitted") {
		t.Fatalf("the omission note was cut off; body starts %q", posted.Body[:100])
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
	secretToken := "ghp_" + "1234567890" + "abcdefghijklmnopqrstuvwxyz"
	manviScript := oldManviCLI + `cat <<'JSON'
{"summary":"Found issue with ` + secretToken + `","comments":[{"path":"pkg/app.go","line":7,"body":"Avoid logging ` + secretToken + `","severity":"warning"}]}
JSON
`
	if err := os.WriteFile(fakeManvi, []byte(manviScript), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	t.Setenv("GITHUB_TOKEN", "test-token")

	// 1. Fork PR: must write scrubbed pr-review.json + review_json output, and perform ZERO GitHub write calls.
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
	forkReviewBytes, err := os.ReadFile(filepath.Join(forkOutDir, "pr-review.json"))
	if err != nil {
		t.Fatalf("expected pr-review.json in forkOutDir: %v", err)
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
	testsupport.RequireShellFakes(t)
	t.Setenv("GITHUB_TOKEN", "ghs_secret_github_token_12345")
	t.Setenv("GH_TOKEN", "ghp_secret_gh_token_67890")

	tmp := t.TempDir()
	envFile := filepath.Join(tmp, "env.txt")
	fakeManvi := filepath.Join(tmp, "manvi")
	script := oldManviCLI + `set -eu
{
  printf 'GITHUB_TOKEN=%s\n' "${GITHUB_TOKEN-__UNSET__}"
  printf 'GH_TOKEN=%s\n' "${GH_TOKEN-__UNSET__}"
} > "` + envFile + `"
printf '{"summary":"ok","comments":[]}\n'
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake manvi: %v", err)
	}

	_, _, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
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
	if err := os.WriteFile(filepath.Join(binDir, "manvi"), []byte(oldManviCLI+"echo 'manvi crashed' >&2\nexit 1\n"), 0o755); err != nil {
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
	manviScript := oldManviCLI + `printf '{"reviewed_head_sha":"` + headSHA + `","summary":"Review summary","comments":[{"path":"app.go","line":2,"body":"Check return value"}]}\n'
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
		"schema":   prgate.ReviewSchemaVersion,
		"head_sha": headSHA,
		"event":    "COMMENT",
		"body":     "Looks good",
		"comments": []any{},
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
	script := oldManviCLI + "cat <<'JSON'\n" +
		`{"reviewed_head_sha":"` + headSHA + `","verdict":"` + verdict + `","summary":"` + summary + ` ` + secretToken + `","comments":[{"path":"app.go","line":2,"body":"Check token ` + secretToken + `","severity":"warning"}]}` +
		"\nJSON\nexit " + string(rune('0'+exitCode/10)) + string(rune('0'+exitCode%10)) + "\n"
	if exitCode < 10 {
		script = oldManviCLI + "cat <<'JSON'\n" +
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
			name:           "advisory_exit0_same_repo",
			mode:           "advisory",
			manviExit:      0,
			verdict:        "no_concerns_found",
			summary:        "No concerns",
			fork:           false,
			wantExitCode:   prgate.ExitPass,
			wantOutcome:    prgate.OutcomeSuccess,
			wantReviewPost: true,
		},
		{
			name:           "enforce_exit0_same_repo",
			mode:           "enforce",
			manviExit:      0,
			verdict:        "no_concerns_found",
			summary:        "No concerns in enforce",
			fork:           false,
			wantExitCode:   prgate.ExitPass,
			wantOutcome:    prgate.OutcomeSuccess,
			wantReviewPost: true,
		},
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
			if report.Outcome != tc.wantOutcome || report.ExitCode != tc.wantExitCode || report.StatusState != tc.wantOutcome {
				t.Fatalf("pr-gate.json = %+v, want outcome and status %q, exit %d", report, tc.wantOutcome, tc.wantExitCode)
			}
			// A clean review leaves the static gate's own description.
			if tc.manviExit != 0 && !strings.Contains(report.StatusDescription, "manvi review") {
				t.Fatalf("status description %q does not name the review", report.StatusDescription)
			}
			if tc.fork {
				if len(statuses) != 0 {
					t.Fatalf("fork PR posted statuses %+v", statuses)
				}
			} else if want := (commitStatus{State: report.StatusState, Description: report.StatusDescription}); len(statuses) != 1 || statuses[0] != want {
				t.Fatalf("posted statuses %+v, want exactly %+v", statuses, want)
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
			if gotSchema, _ := decoded["schema"].(string); gotSchema != prgate.ReviewSchemaVersion {
				t.Fatalf("schema = %q, want %q", gotSchema, prgate.ReviewSchemaVersion)
			}
			if gotHead, _ := decoded["head_sha"].(string); gotHead != headSHA {
				t.Fatalf("head_sha = %q, want %q", gotHead, headSHA)
			}
			wantArtifactEvent := "COMMENT"
			if tc.manviExit == 10 {
				wantArtifactEvent = "REQUEST_CHANGES"
			}
			if gotEvent, _ := decoded["event"].(string); gotEvent != wantArtifactEvent {
				t.Fatalf("artifact event = %q, want %q", gotEvent, wantArtifactEvent)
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
				// The commit status carries the verdict, also in enforce mode.
				if reviewPosts[0].Event != "COMMENT" {
					t.Fatalf("posted review event = %q, want COMMENT", reviewPosts[0].Event)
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

// The commit button needs the reviewed line itself, read from the head commit and
// not from the working tree.
func TestRunManviReviewActionOffersCommitButtonFromHeadSource(t *testing.T) {
	testsupport.RequireShellFakes(t)
	repo := t.TempDir()
	runGitMQTest(t, repo, "init", "-b", "main")
	source := filepath.Join(repo, "a.py")
	if err := os.WriteFile(source, []byte("def f(a, b):\n    if a == b:\n        return 1\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGitMQTest(t, repo, "add", "a.py")
	runGitMQTest(t, repo, "commit", "-m", "head")
	headSHA := runGitMQTest(t, repo, "rev-parse", "HEAD")
	if err := os.WriteFile(source, []byte("changed after the commit\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	fakeManvi := filepath.Join(t.TempDir(), "manvi")
	script := oldManviCLI + `cat <<'JSON'
{"comments":[
{"path":"a.py","line":2,"quote":"if a == b:","body":"whole","suggested_patch":"    if same(a, b):\n"},
{"path":"a.py","line":2,"quote":"    if a == b:","body":"de-indented","suggested_patch":"if same(a, b):"},
{"path":"a.py","line":2,"quote":"a == b","body":"partial","suggested_patch":"same(a, b)"},
{"path":"a.py","line":99,"quote":"if a == b:","body":"past the end","suggested_patch":"    if same(a, b):"},
{"path":"../a.py","line":2,"quote":"if a == b:","body":"outside","suggested_patch":"    if same(a, b):"},
{"path":"none.py","line":2,"quote":"if a == b:","body":"no such file","suggested_patch":"    if same(a, b):"}
]}
JSON
`
	if err := os.WriteFile(fakeManvi, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	req, _, _, _, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
		ManviBin: fakeManvi, RepoRoot: repo, BaseSHA: headSHA, HeadSHA: headSHA, Timeout: 15 * time.Second,
	})
	if err != nil {
		t.Fatal(err)
	}
	if len(req.Comments) != 6 {
		t.Fatalf("comments = %d, want 6", len(req.Comments))
	}
	for i, c := range req.Comments {
		want := "to apply by hand:\n\n```\n"
		if i == 0 {
			want = "```suggestion\n    if same(a, b):\n```"
		}
		if !strings.Contains(c.Body, want) || strings.Contains(c.Body, "```suggestion") != (i == 0) {
			t.Errorf("comment %d: want %q in:\n%s", i, want, c.Body)
		}
	}
}

func TestRunManviReviewActionEmitsPRReviewV1Schema(t *testing.T) {
	testsupport.RequireShellFakes(t)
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

	cases := []struct {
		name      string
		exitCode  int
		verdict   string
		wantEvent string
	}{
		{name: "ok_emits_comment", exitCode: 0, verdict: "no_concerns_found", wantEvent: "COMMENT"},
		{name: "changes_required_emits_request_changes", exitCode: 10, verdict: "changes_required", wantEvent: "REQUEST_CHANGES"},
		{name: "needs_review_emits_comment", exitCode: 11, verdict: "needs_review", wantEvent: "COMMENT"},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			tmp := t.TempDir()
			fakeManvi := filepath.Join(tmp, "manvi")
			writeFakeManviReviewScript(t, fakeManvi, headSHA, secretToken, tc.verdict, "Summary text", tc.exitCode)

			req, raw, _, gotExit, err := runManviReviewAction(context.Background(), manviReviewActionOptions{
				ManviBin: fakeManvi,
				Scrubber: scrubber,
				RepoRoot: tmp,
				BaseSHA:  baseSHA,
				HeadSHA:  headSHA,
				Timeout:  15 * time.Second,
			})
			if err != nil {
				t.Fatalf("runManviReviewAction: %v", err)
			}
			if gotExit != tc.exitCode {
				t.Fatalf("exitCode = %d, want %d", gotExit, tc.exitCode)
			}
			if req.Event != tc.wantEvent {
				t.Fatalf("req.Event = %q, want %q", req.Event, tc.wantEvent)
			}
			if strings.Contains(string(raw), secretToken) {
				t.Fatalf("emitted pr-review.json leaked secret: %s", string(raw))
			}

			var doc map[string]any
			if err := json.Unmarshal(raw, &doc); err != nil {
				t.Fatalf("unmarshal emitted pr-review.json: %v", err)
			}
			if got, _ := doc["schema"].(string); got != "devcouncil.pr_review/v1" {
				t.Fatalf("schema = %q, want devcouncil.pr_review/v1", got)
			}
			if got, _ := doc["head_sha"].(string); got != headSHA {
				t.Fatalf("head_sha = %q, want %q", got, headSHA)
			}
			if got, _ := doc["event"].(string); got != tc.wantEvent {
				t.Fatalf("event = %q, want %q", got, tc.wantEvent)
			}
			if got, _ := doc["body"].(string); !strings.Contains(got, "Summary text") {
				t.Fatalf("body = %q, want Summary text", got)
			}
			comments, ok := doc["comments"].([]any)
			if !ok || len(comments) != 1 {
				t.Fatalf("comments = %#v, want 1 comment", doc["comments"])
			}

			// Round-trip: emitted pr-review.json must parse cleanly through ParseManviReviewArtifact.
			parsed, parsedSHA, err := prgate.ParseManviReviewArtifact(raw, headSHA)
			if err != nil {
				t.Fatalf("ParseManviReviewArtifact round-trip failed: %v", err)
			}
			if parsedSHA != headSHA {
				t.Fatalf("parsedSHA = %q, want %q", parsedSHA, headSHA)
			}
			if parsed.Event != tc.wantEvent {
				t.Fatalf("parsed.Event = %q, want %q", parsed.Event, tc.wantEvent)
			}
		})
	}
}

func TestRunPRGateActionSameRepoResolvesAddressedThreads(t *testing.T) {
	testsupport.RequireShellFakes(t)

	fpAddressed := prgate.FindingFingerprint("app.go", "bug", "old quote")
	fpActive := prgate.FindingFingerprint("app.go", "bug", "still active")
	fpUnplaced := prgate.FindingFingerprint("unplaced.go", "bug", "unplaced old")
	fpOther := prgate.FindingFingerprint("other.go", "bug", "other file")

	makeThread := func(id, path, fp string, outdated bool) map[string]any {
		return map[string]any{
			"id":         id,
			"isResolved": false,
			"isOutdated": outdated,
			"path":       path,
			"comments": map[string]any{
				"totalCount": 1,
				"nodes": []map[string]any{{
					"id":     "PRRC_" + id,
					"body":   "Warning\n\n" + prgate.FindingMarker(fp),
					"author": map[string]any{"__typename": "Bot", "login": "github-actions"},
				}},
			},
		}
	}

	type testCase struct {
		name              string
		manviJSON         func(baseSHA, headSHA string) string
		existingComments  []map[string]any
		threads           []map[string]any
		resolveErrPayload string
		wantResolved      []string
		wantGraphQLCalls  int // -1 means >= 1
		wantReviewPosts   int
		wantWarning       bool
		wantOrder         []string // optional subsequence check on callOrder
	}

	cases := []testCase{
		{
			name: "clean_push_resolves_addressed_before_status",
			manviJSON: func(_, headSHA string) string {
				return `{"reviewed_head_sha":"` + headSHA + `","summary":"","comments":[],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`
			},
			threads: []map[string]any{
				makeThread("PRRT_addressed", "app.go", fpAddressed, false),
			},
			wantResolved:     []string{"PRRT_addressed"},
			wantGraphQLCalls: -1,
			wantReviewPosts:  0,
			wantOrder:        []string{"resolve:PRRT_addressed", "status:success"},
		},
		{
			name: "dedup_and_unplaced_keep_open_while_resolving_addressed",
			manviJSON: func(_, headSHA string) string {
				return `{"reviewed_head_sha":"` + headSHA + `","summary":"","comments":[{"path":"app.go","line":2,"body":"Still broken","severity":"warning","category":"bug","quote":"still active"}],"unanchored_findings":["f-unplaced"],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}],"findings":[{"id":"f-unplaced","severity":"warning","summary":"Unplaced finding","location":"unplaced.go:99"}]}}`
			},
			existingComments: []map[string]any{
				{
					"id":      501,
					"node_id": "PRRC_PRRT_active",
					"path":    "app.go",
					"line":    2,
					"body":    "Warning\n\n" + prgate.FindingMarker(fpActive),
					"user":    map[string]any{"login": prgate.DefaultStickyBotLogin, "type": "Bot"},
				},
			},
			threads: []map[string]any{
				makeThread("PRRT_active", "app.go", fpActive, false),
				makeThread("PRRT_unplaced", "unplaced.go", fpUnplaced, false),
				makeThread("PRRT_addressed", "app.go", fpAddressed, false),
			},
			wantResolved:     []string{"PRRT_addressed"},
			wantGraphQLCalls: -1,
			wantReviewPosts:  1,
			wantOrder:        []string{"review", "resolve:PRRT_addressed", "status:success"},
		},
		{
			name: "incremental_scope_only_resolves_outdated_in_reviewed_files",
			manviJSON: func(baseSHA, headSHA string) string {
				return `{"reviewed_head_sha":"` + headSHA + `","summary":"","comments":[],"incremental_from_sha":"` + baseSHA + `","files_reviewed":["app.go"],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`
			},
			threads: []map[string]any{
				makeThread("PRRT_outdated_reviewed", "app.go", fpAddressed, true),
				makeThread("PRRT_current_reviewed", "app.go", fpActive, false),
				makeThread("PRRT_outdated_unreviewed", "other.go", fpOther, true),
			},
			wantResolved:     []string{"PRRT_outdated_reviewed"},
			wantGraphQLCalls: -1,
			wantReviewPosts:  0,
		},
		{
			name: "incomplete_review_skips_thread_resolution",
			manviJSON: func(_, headSHA string) string {
				return `{"reviewed_head_sha":"` + headSHA + `","summary":"","comments":[],"files_omitted":["big.go"],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`
			},
			threads: []map[string]any{
				makeThread("PRRT_addressed", "app.go", fpAddressed, false),
			},
			wantResolved:     nil,
			wantGraphQLCalls: 0,
			wantReviewPosts:  0,
		},
		{
			name: "graphql_error_is_non_fatal_warning",
			manviJSON: func(_, headSHA string) string {
				return `{"reviewed_head_sha":"` + headSHA + `","summary":"","comments":[],"review_record":{"reviewers":[{"persona":"security-reviewer","status":"completed"}]}}`
			},
			threads: []map[string]any{
				makeThread("PRRT_addressed", "app.go", fpAddressed, false),
			},
			resolveErrPayload: `{"errors":[{"type":"FORBIDDEN","message":"Resource not accessible by integration"}]}`,
			wantResolved:      nil,
			wantGraphQLCalls:  -1,
			wantReviewPosts:   0,
			wantWarning:       true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			var (
				resolvedIDs  []string
				callOrder    []string
				graphqlCalls int
				reviewPosts  int
				statusStates []string
			)
			srv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
				body, _ := io.ReadAll(r.Body)
				w.Header().Set("Content-Type", "application/json")
				switch {
				case r.Method == http.MethodPost && r.URL.Path == "/graphql":
					graphqlCalls++
					var req struct {
						Query     string         `json:"query"`
						Variables map[string]any `json:"variables"`
					}
					_ = json.Unmarshal(body, &req)
					if strings.Contains(req.Query, "resolveReviewThread") {
						id, _ := req.Variables["threadId"].(string)
						if tc.resolveErrPayload != "" {
							_, _ = w.Write([]byte(tc.resolveErrPayload))
							return
						}
						resolvedIDs = append(resolvedIDs, id)
						callOrder = append(callOrder, "resolve:"+id)
						_ = json.NewEncoder(w).Encode(map[string]any{
							"data": map[string]any{
								"resolveReviewThread": map[string]any{
									"thread": map[string]any{"id": id, "isResolved": true},
								},
							},
						})
						return
					}
					_ = json.NewEncoder(w).Encode(map[string]any{
						"data": map[string]any{
							"repository": map[string]any{
								"pullRequest": map[string]any{
									"reviewThreads": map[string]any{
										"pageInfo": map[string]any{"hasNextPage": false, "endCursor": ""},
										"nodes":    tc.threads,
									},
								},
							},
						},
					})
				case r.Method == http.MethodGet && strings.Contains(r.URL.Path, "/pulls/") && strings.HasSuffix(r.URL.Path, "/comments"):
					if tc.existingComments == nil {
						_, _ = w.Write([]byte(`[]`))
					} else {
						_ = json.NewEncoder(w).Encode(tc.existingComments)
					}
				case r.Method == http.MethodGet && strings.HasSuffix(r.URL.Path, "/comments"):
					_, _ = w.Write([]byte(`[]`))
				case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/comments"):
					_, _ = w.Write([]byte(`{"id":101,"body":"ok"}`))
				case r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/reviews"):
					reviewPosts++
					callOrder = append(callOrder, "review")
					_, _ = w.Write([]byte(`{"id":202,"state":"COMMENTED"}`))
				case r.Method == http.MethodPost && strings.Contains(r.URL.Path, "/statuses/"):
					var p struct {
						State string `json:"state"`
					}
					_ = json.Unmarshal(body, &p)
					statusStates = append(statusStates, p.State)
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
			manviScript := oldManviCLI + "cat <<'JSON'\n" + tc.manviJSON(baseSHA, headSHA) + "\nJSON\n"
			if err := os.WriteFile(filepath.Join(binDir, "manvi"), []byte(manviScript), 0o755); err != nil {
				t.Fatalf("write fake manvi: %v", err)
			}

			tmp := t.TempDir()
			outDir := filepath.Join(tmp, "out")
			ghOut := filepath.Join(tmp, "gh-output")
			t.Setenv("GITHUB_TOKEN", "test-token")
			t.Setenv("GITHUB_OUTPUT", ghOut)

			var stdoutBuf bytes.Buffer
			origStdout := os.Stdout
			rPipe, wPipe, pipeErr := os.Pipe()
			if pipeErr != nil {
				t.Fatalf("os.Pipe: %v", pipeErr)
			}
			os.Stdout = wPipe
			doneRead := make(chan struct{})
			go func() {
				_, _ = io.Copy(&stdoutBuf, rPipe)
				close(doneRead)
			}()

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

			_ = wPipe.Close()
			os.Stdout = origStdout
			<-doneRead
			_ = rPipe.Close()

			if exitCode != prgate.ExitPass {
				t.Fatalf("exitCode = %d, want %d (stdout:\n%s)", exitCode, prgate.ExitPass, stdoutBuf.String())
			}
			if reviewPosts != tc.wantReviewPosts {
				t.Fatalf("reviewPosts = %d, want %d", reviewPosts, tc.wantReviewPosts)
			}
			if len(statusStates) != 1 || statusStates[0] != "success" {
				t.Fatalf("statusStates = %v, want [success]", statusStates)
			}
			if tc.wantGraphQLCalls == 0 && graphqlCalls != 0 {
				t.Fatalf("graphqlCalls = %d, want 0", graphqlCalls)
			}
			if tc.wantGraphQLCalls < 0 && graphqlCalls == 0 {
				t.Fatalf("expected GraphQL calls, got 0")
			}
			if strings.Join(resolvedIDs, ",") != strings.Join(tc.wantResolved, ",") {
				t.Fatalf("resolvedIDs = %v, want %v", resolvedIDs, tc.wantResolved)
			}
			if tc.wantWarning {
				if !strings.Contains(stdoutBuf.String(), "::warning::") || !strings.Contains(stdoutBuf.String(), "addressed review threads") {
					t.Fatalf("expected warning annotation in stdout, got:\n%s", stdoutBuf.String())
				}
			}
			if len(tc.wantOrder) > 0 {
				idx := 0
				for _, ev := range callOrder {
					if ev == tc.wantOrder[idx] {
						idx++
						if idx == len(tc.wantOrder) {
							break
						}
					}
				}
				if idx != len(tc.wantOrder) {
					t.Fatalf("callOrder = %v, want subsequence %v", callOrder, tc.wantOrder)
				}
			}
		})
	}
}
