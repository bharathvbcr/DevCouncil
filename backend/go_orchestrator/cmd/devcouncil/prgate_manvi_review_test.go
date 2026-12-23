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
	writeFakeScrubbingDCRedact(t, filepath.Join(binDir, "dcredact"), "")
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
	secretToken := "ghp_1234567890abcdefghijklmnopqrstuvwxyz"
	writeFakeScrubbingDCRedact(t, filepath.Join(binDir, "dcredact"), secretToken)
	fakeManvi := filepath.Join(binDir, "manvi")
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

func writeFakeScrubbingDCRedact(t *testing.T, dest, secret string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	pyPath, err := exec.LookPath("python3")
	if err != nil {
		t.Skip("python3 required for fake dcredact script")
	}
	script := "#!/bin/sh\nexec " + pyPath + ` -c '
import json, sys
secret = sys.argv[1]
args = sys.argv[2:]
if args and args[0] == "health":
    print(json.dumps({"ok": True, "id": "dcredact", "component": "dc-redact", "version": "0.2.5", "schema_version": 1, "limits": {"max_request_bytes": 8388608, "max_text_bytes": 1048576}}))
    sys.exit(0)
req = json.loads(sys.stdin.read())
t = req["text"]
in_bytes = len(t.encode("utf-8"))
spans = 0
kinds = []
if secret and secret in t:
    spans = t.count(secret)
    t = t.replace(secret, "[REDACTED]")
    kinds = ["github_token"]
out_bytes = len(t.encode("utf-8"))
print(json.dumps({"ok": True, "id": "dcredact", "component": "dc-redact", "schema_version": 1, "redaction_ran": True, "text": t, "redacted_lines": 1 if spans else 0, "redacted_spans": spans, "kinds": kinds, "input_bytes": in_bytes, "output_bytes": out_bytes}))
' ` + "'" + secret + "'" + ` "$@"` + "\n"
	if err := os.WriteFile(dest, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake dcredact: %v", err)
	}
}
