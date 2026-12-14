package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

// TestPRGateE2EActionEmitFailureNeverPostsSuccess pins that when the gate
// evaluates to success but a report file cannot be written, `pr-gate action`
// publishes an error state everywhere: GITHUB_OUTPUT, the commit status, and
// no sticky comment or job summary carrying the "passed" markdown.
func TestPRGateE2EActionEmitFailureNeverPostsSuccess(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	binDir := makeFakeBinDirForPRGateAction(t, base, head, e2eCleanDCVerify)
	logSHA, _, _ := verify.HashTestLogs("PASS", "")
	attPath := writeTestAttestationForPRGate(t, t.TempDir(), head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})

	var postedStates []string
	commentPosts := 0
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/statuses/"+head:
			var body struct {
				State string `json:"state"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			postedStates = append(postedStates, body.State)
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":1}`))
		case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/issues/17/comments":
			_ = json.NewEncoder(w).Encode([]any{})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/issues/17/comments":
			commentPosts++
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":99}`))
		default:
			t.Fatalf("unexpected GitHub request: %s %s", r.Method, r.URL.String())
		}
	}))
	defer ghSrv.Close()

	t.Setenv("GITHUB_TOKEN", "ghs_fake_test_token")
	outDir := t.TempDir()
	// The SARIF report path is a directory, so the last report write fails
	// after the JSON and markdown files (which say "passed") were written.
	if err := os.MkdirAll(filepath.Join(outDir, "pr-gate.sarif", "blocker"), 0o755); err != nil {
		t.Fatal(err)
	}
	ghOutput := filepath.Join(t.TempDir(), "github_output.txt")
	ghSummary := filepath.Join(t.TempDir(), "github_summary.md")
	t.Setenv("GITHUB_OUTPUT", ghOutput)
	t.Setenv("GITHUB_STEP_SUMMARY", ghSummary)

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", binDir,
		"--base", base,
		"--head", head,
		"--out-dir", outDir,
		"--test-attestation", attPath,
		"--repo-visibility", "public",
		"--github-repository", "octo/repo",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "100",
		"--pr-number", "17",
		"--github-api-base", ghSrv.URL,
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitError {
		t.Fatalf("emit failure exit=%d want %d\nstderr=%s\nstdout=%s", code, prgate.ExitError, stderr.String(), stdout.String())
	}
	if len(postedStates) != 1 || postedStates[0] != "error" {
		t.Fatalf("posted commit statuses = %v, want exactly [error]", postedStates)
	}
	if commentPosts != 0 {
		t.Fatalf("emit failure must not post the success markdown as a sticky comment (posts=%d)", commentPosts)
	}
	outText := mustReadFile(t, ghOutput)
	for _, want := range []string{"outcome=error\n", "exit_code=2\n", "status_state=error\n"} {
		if !strings.Contains(outText, want) {
			t.Fatalf("GITHUB_OUTPUT missing %q:\n%s", want, outText)
		}
	}
	// The report files on disk were written before the failure and still
	// describe the evaluated success, so no report path may be exported.
	for _, want := range []string{"has_sarif=false\n", "report_json=\n", "report_markdown=\n", "report_sarif=\n"} {
		if !strings.Contains(outText, want) {
			t.Fatalf("GITHUB_OUTPUT missing %q after an emission failure:\n%s", want, outText)
		}
	}
	if strings.Contains(outText, "success") {
		t.Fatalf("GITHUB_OUTPUT must not carry a success state:\n%s", outText)
	}
	if b, err := os.ReadFile(ghSummary); err == nil && strings.Contains(string(b), "passed") {
		t.Fatalf("job summary must not carry the success markdown:\n%s", b)
	}
}
