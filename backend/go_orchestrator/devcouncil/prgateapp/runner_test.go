package prgateapp

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/cgi"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

type gitHTTPFixture struct {
	t                  *testing.T
	rootDir            string
	bareDir            string
	workDir            string
	server             *httptest.Server
	cloneURL           string
	uploadPackRequests atomic.Int64
	authVerified       atomic.Bool
	expectedToken      string
}

func newGitHTTPFixture(t *testing.T, expectedToken string) *gitHTTPFixture {
	t.Helper()

	if _, err := exec.LookPath("git"); err != nil {
		t.Skipf("git not available in PATH: %v", err)
	}
	execPathOut, err := exec.Command("git", "--exec-path").Output()
	if err != nil {
		t.Fatalf("git --exec-path: %v", err)
	}
	httpBackend := filepath.Join(strings.TrimSpace(string(execPathOut)), "git-http-backend")
	if _, err := os.Stat(httpBackend); err != nil {
		t.Skipf("git-http-backend not available at %s: %v", httpBackend, err)
	}

	rootDir := t.TempDir()
	bareDir := filepath.Join(rootDir, "repo.git")
	workDir := filepath.Join(rootDir, "work")

	runGit(t, rootDir, "init", "--bare", "--quiet", bareDir)
	runGit(t, bareDir, "config", "http.uploadpack", "true")
	runGit(t, bareDir, "config", "uploadpack.allowAnySHA1InWant", "true")
	runGit(t, bareDir, "config", "uploadpack.allowReachableSHA1InWant", "true")

	runGit(t, rootDir, "init", "--quiet", "-b", "main", workDir)
	runGit(t, workDir, "config", "user.email", "test@example.com")
	runGit(t, workDir, "config", "user.name", "Test Author")
	runGit(t, workDir, "config", "commit.gpgsign", "false")

	f := &gitHTTPFixture{
		t:             t,
		rootDir:       rootDir,
		bareDir:       bareDir,
		workDir:       workDir,
		expectedToken: expectedToken,
	}

	f.server = httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if f.expectedToken != "" {
			want := "Basic " + base64.StdEncoding.EncodeToString([]byte("x-access-token:"+f.expectedToken))
			if r.Header.Get("Authorization") != want {
				w.Header().Set("WWW-Authenticate", `Basic realm="git"`)
				http.Error(w, "authentication required", http.StatusUnauthorized)
				return
			}
			f.authVerified.Store(true)
		}
		if r.Method == http.MethodPost && strings.HasSuffix(r.URL.Path, "/git-upload-pack") {
			f.uploadPackRequests.Add(1)
		}
		handler := &cgi.Handler{
			Path: httpBackend,
			Dir:  rootDir,
			Env: []string{
				"GIT_PROJECT_ROOT=" + rootDir,
				"GIT_HTTP_EXPORT_ALL=1",
				"PATH=" + os.Getenv("PATH"),
			},
		}
		handler.ServeHTTP(w, r)
	}))
	t.Cleanup(f.server.Close)

	f.cloneURL = f.server.URL + "/repo.git"
	return f
}

func (f *gitHTTPFixture) commitFile(name, content, msg string) string {
	f.t.Helper()
	full := filepath.Join(f.workDir, name)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		f.t.Fatalf("mkdir %s: %v", full, err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		f.t.Fatalf("write %s: %v", full, err)
	}
	runGit(f.t, f.workDir, "add", name)
	runGit(f.t, f.workDir, "commit", "--quiet", "-m", msg)
	return runGit(f.t, f.workDir, "rev-parse", "HEAD")
}

func (f *gitHTTPFixture) commitN(n int, prefix string) string {
	f.t.Helper()
	var sha string
	for i := 1; i <= n; i++ {
		sha = f.commitFile(
			fmt.Sprintf("%s.txt", prefix),
			fmt.Sprintf("%s-%d\n", prefix, i),
			fmt.Sprintf("%s commit %d", prefix, i),
		)
	}
	return sha
}

func (f *gitHTTPFixture) pushAll() {
	f.t.Helper()
	runGit(f.t, f.workDir, "push", "--quiet", f.bareDir, "--all")
}

func runGit(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_CONFIG_GLOBAL=/dev/null",
		"GIT_TERMINAL_PROMPT=0",
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %s in %s failed: %v\n%s", strings.Join(args, " "), dir, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

// writeFakeDevCouncil creates an executable shell script outside repoDir that:
//  1. verifies token and askpass.sh were purged from workDir before execution,
//  2. verifies no partial-clone promisor remote is configured in the repo,
//  3. runs `git merge-base <base> <head>` inside `--repo`,
//  4. emits a valid prgate.Report JSON to `--json-out`.
func writeFakeDevCouncil(t *testing.T) string {
	t.Helper()
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "devcouncil")
	script := `#!/bin/sh
set -eu
repo=""
base=""
head=""
json_out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --head) head="$2"; shift 2 ;;
    --json-out) json_out="$2"; shift 2 ;;
    *) shift ;;
  esac
done

work_dir="$(dirname "$repo")"
if [ -e "$work_dir/token" ] || [ -e "$work_dir/askpass.sh" ]; then
  echo "auth files were not purged before devcouncil ran" >&2
  exit 3
fi

if git -C "$repo" config --local --get-regexp 'promisor|partialclonefilter' >/dev/null 2>&1; then
  echo "unexpected partial-clone promisor config found" >&2
  exit 4
fi

mb="$(git -C "$repo" merge-base "$base" "$head")"
cat > "$json_out" <<EOF
{"schema":"devcouncil.pr_gate/v1","outcome":"success","exit_code":0,"mode":"enforce","base_sha":"$base","head_sha":"$head","merge_base_sha":"$mb"}
EOF
`
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devcouncil: %v", err)
	}
	return binPath
}

func TestCLIRunnerDeepenShallowFetchMergeBase(t *testing.T) {
	fakeBin := writeFakeDevCouncil(t)

	t.Run("single_commit_PR", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitN(3, "main")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
		headSHA := fx.commitFile("feature.txt", "one\n", "single PR commit")
		fx.pushAll()

		runner := &CLIRunner{DevCouncilBin: fakeBin, Timeout: 30 * time.Second}
		rep, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
		})
		if err != nil {
			t.Fatalf("CLIRunner.Run failed: %v", err)
		}
		if rep.Outcome != prgate.OutcomeSuccess {
			t.Fatalf("outcome = %q, want %q", rep.Outcome, prgate.OutcomeSuccess)
		}
		if rep.MergeBaseSHA != baseSHA {
			t.Fatalf("merge_base_sha = %q, want %q", rep.MergeBaseSHA, baseSHA)
		}
		if got := fx.uploadPackRequests.Load(); got != 1 {
			t.Fatalf("upload-pack requests = %d, want 1 (resolved in initial fetch)", got)
		}
	})

	t.Run("multi_commit_PR", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitN(5, "main")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
		headSHA := fx.commitN(6, "feature")
		fx.pushAll()

		runner := &CLIRunner{DevCouncilBin: fakeBin, Timeout: 30 * time.Second}
		rep, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
		})
		if err != nil {
			t.Fatalf("CLIRunner.Run failed: %v", err)
		}
		if rep.MergeBaseSHA != baseSHA {
			t.Fatalf("merge_base_sha = %q, want %q", rep.MergeBaseSHA, baseSHA)
		}
		if got := fx.uploadPackRequests.Load(); got != 1 {
			t.Fatalf("upload-pack requests = %d, want 1", got)
		}
	})

	t.Run("zero_commit_diff", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitN(3, "main")
		fx.pushAll()

		runner := &CLIRunner{DevCouncilBin: fakeBin, Timeout: 30 * time.Second}
		rep, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  baseSHA,
		})
		if err != nil {
			t.Fatalf("CLIRunner.Run failed: %v", err)
		}
		if rep.MergeBaseSHA != baseSHA {
			t.Fatalf("merge_base_sha = %q, want %q", rep.MergeBaseSHA, baseSHA)
		}
		if got := fx.uploadPackRequests.Load(); got != 1 {
			t.Fatalf("upload-pack requests = %d, want 1", got)
		}
	})

	t.Run("diverged_PR", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		ancestorSHA := fx.commitN(4, "common")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", ancestorSHA)
		headSHA := fx.commitN(7, "feature")
		runGit(t, fx.workDir, "checkout", "--quiet", "main")
		baseSHA := fx.commitN(8, "main")
		fx.pushAll()

		runner := &CLIRunner{DevCouncilBin: fakeBin, Timeout: 30 * time.Second}
		rep, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
		})
		if err != nil {
			t.Fatalf("CLIRunner.Run failed: %v", err)
		}
		if rep.MergeBaseSHA != ancestorSHA {
			t.Fatalf("merge_base_sha = %q, want %q", rep.MergeBaseSHA, ancestorSHA)
		}
		if got := fx.uploadPackRequests.Load(); got != 1 {
			t.Fatalf("upload-pack requests = %d, want 1", got)
		}
	})

	t.Run("deep_history_requires_deepening", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		ancestorSHA := fx.commitN(2, "common")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", ancestorSHA)
		headSHA := fx.commitN(65, "feature")
		runGit(t, fx.workDir, "checkout", "--quiet", "main")
		baseSHA := fx.commitN(10, "main")
		fx.pushAll()

		// Uses default InitialFetchDepth (50): initial fetch cannot see ancestorSHA
		// (65 commits behind head), so one --deepen=50 iteration is required.
		runner := &CLIRunner{DevCouncilBin: fakeBin, Timeout: 30 * time.Second}
		rep, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
		})
		if err != nil {
			t.Fatalf("CLIRunner.Run failed: %v", err)
		}
		if rep.MergeBaseSHA != ancestorSHA {
			t.Fatalf("merge_base_sha = %q, want %q", rep.MergeBaseSHA, ancestorSHA)
		}
		if got := fx.uploadPackRequests.Load(); got < 2 {
			t.Fatalf("upload-pack requests = %d, want >= 2 (initial fetch + deepen)", got)
		}
	})

	t.Run("unrelated_histories_terminate_cleanly", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitN(6, "main")
		runGit(t, fx.workDir, "checkout", "--quiet", "--orphan", "orphan")
		runGit(t, fx.workDir, "rm", "-rf", "--quiet", ".")
		headSHA := fx.commitN(5, "orphan")
		fx.pushAll()

		runner := &CLIRunner{
			DevCouncilBin:     fakeBin,
			Timeout:           30 * time.Second,
			InitialFetchDepth: 2,
			MaxFetchDepth:     1000,
			MaxDeepenAttempts: 10,
		}
		_, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
		})
		if err == nil {
			t.Fatal("expected error for unrelated histories, got nil")
		}
		if !strings.Contains(err.Error(), "unrelated histories") {
			t.Fatalf("error = %q, want message mentioning unrelated histories", err.Error())
		}
		// Depth progression: 2 -> +2 (4) -> +4 (8, unshallows both 6-commit and
		// 5-commit histories). Loop must stop once .git/shallow disappears rather
		// than exhausting MaxDeepenAttempts (10).
		if got := fx.uploadPackRequests.Load(); got > 4 {
			t.Fatalf("upload-pack requests = %d, expected loop to stop once .git/shallow disappeared", got)
		}
	})

	t.Run("depth_cap_stops_deepening", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		ancestorSHA := fx.commitN(2, "common")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", ancestorSHA)
		headSHA := fx.commitN(20, "feature")
		runGit(t, fx.workDir, "checkout", "--quiet", "main")
		baseSHA := fx.commitN(3, "main")
		fx.pushAll()

		runner := &CLIRunner{
			DevCouncilBin:     fakeBin,
			Timeout:           30 * time.Second,
			InitialFetchDepth: 2,
			MaxFetchDepth:     6,
			MaxDeepenAttempts: 5,
		}
		_, err := runner.Run(context.Background(), RunRequest{
			Owner:    "acme",
			Repo:     "widget",
			CloneURL: fx.cloneURL,
			BaseSHA:  baseSHA,
			HeadSHA:  headSHA,
		})
		if err == nil {
			t.Fatal("expected depth limit error, got nil")
		}
		if !strings.Contains(err.Error(), "shallow fetch depth limit") {
			t.Fatalf("error = %q, want shallow fetch depth limit error", err.Error())
		}
	})

	t.Run("install_token_used_for_deepen_and_purged_before_devcouncil", func(t *testing.T) {
		const token = "ghs_test_private_install_token_987654"
		fx := newGitHTTPFixture(t, token)
		ancestorSHA := fx.commitN(2, "common")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", ancestorSHA)
		headSHA := fx.commitN(12, "feature")
		runGit(t, fx.workDir, "checkout", "--quiet", "main")
		baseSHA := fx.commitN(4, "main")
		fx.pushAll()

		runner := &CLIRunner{
			DevCouncilBin:     fakeBin,
			Timeout:           30 * time.Second,
			InitialFetchDepth: 3,
			MaxFetchDepth:     50,
			MaxDeepenAttempts: 5,
		}
		rep, err := runner.Run(context.Background(), RunRequest{
			Owner:        "acme",
			Repo:         "private-widget",
			CloneURL:     fx.cloneURL,
			InstallToken: token,
			BaseSHA:      baseSHA,
			HeadSHA:      headSHA,
			Private:      true,
		})
		if err != nil {
			t.Fatalf("CLIRunner.Run failed on authenticated deepen: %v", err)
		}
		if !fx.authVerified.Load() {
			t.Fatal("expected HTTP Basic auth with InstallToken to be verified")
		}
		if rep.MergeBaseSHA != ancestorSHA {
			t.Fatalf("merge_base_sha = %q, want %q", rep.MergeBaseSHA, ancestorSHA)
		}
		if got := fx.uploadPackRequests.Load(); got < 2 {
			t.Fatalf("upload-pack requests = %d, want >= 2", got)
		}
	})
}

func writeRecordingFakeDevCouncil(t *testing.T, markerPath, scopeOutPath string) string {
	t.Helper()
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "devcouncil")
	script := fmt.Sprintf(`#!/bin/sh
set -eu
echo "invoked" >> %q
printf '%%s' "${DEVCOUNCIL_SCOPE_FILES:-}" > %q
repo=""
base=""
head=""
json_out=""
while [ $# -gt 0 ]; do
  case "$1" in
    --repo) repo="$2"; shift 2 ;;
    --base) base="$2"; shift 2 ;;
    --head) head="$2"; shift 2 ;;
    --json-out) json_out="$2"; shift 2 ;;
    *) shift ;;
  esac
done
mb="$(git -C "$repo" merge-base "$base" "$head")"
cat > "$json_out" <<EOF
{"schema":"devcouncil.pr_gate/v1","outcome":"success","exit_code":0,"mode":"enforce","base_sha":"$base","head_sha":"$head","merge_base_sha":"$mb"}
EOF
`, markerPath, scopeOutPath)
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write recording fake devcouncil: %v", err)
	}
	return binPath
}

func TestCLIRunnerIncrementalSynchronizePush(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	baseSHA := fx.commitFile("base.go", "package main\n", "base commit")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
	head1SHA := fx.commitFile("a.go", "package main\nfunc A() int { return 1 }\n", "add a.go")
	fx.pushAll()

	marker := filepath.Join(t.TempDir(), "invocations.log")
	scopeOut := filepath.Join(t.TempDir(), "scope.json")
	runner := &CLIRunner{
		DevCouncilBin: writeRecordingFakeDevCouncil(t, marker, scopeOut),
		Timeout:       30 * time.Second,
	}

	first, err := runner.RunWithState(context.Background(), RunRequest{
		Owner:    "acme",
		Repo:     "widget",
		CloneURL: fx.cloneURL,
		BaseSHA:  baseSHA,
		HeadSHA:  head1SHA,
	})
	if err != nil {
		t.Fatalf("first RunWithState: %v", err)
	}
	if first.CanonicalPatchID == "" || first.FilePatchIDs["a.go"] == "" {
		t.Fatalf("expected non-empty patch IDs, got canonical=%q files=%v", first.CanonicalPatchID, first.FilePatchIDs)
	}

	// Normal synchronize push adding b.go on top of head1SHA.
	head2SHA := fx.commitFile("b.go", "package main\nfunc B() int { return 2 }\n", "add b.go")
	fx.pushAll()

	second, err := runner.RunWithState(context.Background(), RunRequest{
		Owner:                 "acme",
		Repo:                  "widget",
		CloneURL:              fx.cloneURL,
		BaseSHA:               baseSHA,
		HeadSHA:               head2SHA,
		LastReviewedSHA:       head1SHA,
		BeforeSHA:             head1SHA,
		PriorCanonicalPatchID: first.CanonicalPatchID,
		PriorFilePatchIDs:     first.FilePatchIDs,
		PriorConclusion:       "success",
	})
	if err != nil {
		t.Fatalf("second RunWithState: %v", err)
	}
	if second.NoOpRebase {
		t.Fatal("expected incremental push with new file not to be treated as no-op rebase")
	}
	if second.IncrementalFrom != head1SHA {
		t.Fatalf("IncrementalFrom = %q, want %q", second.IncrementalFrom, head1SHA)
	}
	if !slices.Equal(second.ReviewedFiles, []string{"b.go"}) {
		t.Fatalf("ReviewedFiles = %v, want [b.go]", second.ReviewedFiles)
	}
	if second.Report.BaseSHA != head1SHA || second.Report.MergeBaseSHA != head1SHA {
		t.Fatalf("expected incremental pr-gate base=%s, got base=%s merge_base=%s", head1SHA, second.Report.BaseSHA, second.Report.MergeBaseSHA)
	}
	if second.FilePatchIDs["a.go"] == "" || second.FilePatchIDs["b.go"] == "" {
		t.Fatalf("expected both a.go and b.go in updated FilePatchIDs, got %v", second.FilePatchIDs)
	}
}

func TestCLIRunnerNoOpRebaseSkipsRunner(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	base1SHA := fx.commitFile("main.txt", "line1\nline2\n", "base1")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", base1SHA)
	head1SHA := fx.commitFile("feature.go", "package main\n\nfunc Feature() int { return 42 }\n", "feature commit")
	fx.pushAll()

	marker := filepath.Join(t.TempDir(), "invocations.log")
	scopeOut := filepath.Join(t.TempDir(), "scope.json")
	runner := &CLIRunner{
		DevCouncilBin: writeRecordingFakeDevCouncil(t, marker, scopeOut),
		Timeout:       30 * time.Second,
	}

	first, err := runner.RunWithState(context.Background(), RunRequest{
		Owner:    "acme",
		Repo:     "widget",
		CloneURL: fx.cloneURL,
		BaseSHA:  base1SHA,
		HeadSHA:  head1SHA,
	})
	if err != nil {
		t.Fatalf("first RunWithState: %v", err)
	}

	// Advance main with an unrelated change and rebase feature onto new main.
	runGit(t, fx.workDir, "checkout", "--quiet", "main")
	base2SHA := fx.commitFile("unrelated.txt", "new main work\n", "advance main")
	runGit(t, fx.workDir, "checkout", "--quiet", "feature")
	runGit(t, fx.workDir, "rebase", "--quiet", "main")
	head2SHA := runGit(t, fx.workDir, "rev-parse", "HEAD")
	if head2SHA == head1SHA {
		t.Fatal("expected rebase to produce a new head SHA")
	}
	runGit(t, fx.workDir, "push", "--quiet", "--force", fx.bareDir, "main", "feature")

	// Remove marker before no-op rebase run to verify devcouncil is never invoked.
	_ = os.Remove(marker)

	second, err := runner.RunWithState(context.Background(), RunRequest{
		Owner:                 "acme",
		Repo:                  "widget",
		CloneURL:              fx.cloneURL,
		BaseSHA:               base2SHA,
		HeadSHA:               head2SHA,
		LastReviewedSHA:       head1SHA,
		BeforeSHA:             head1SHA,
		PriorCanonicalPatchID: first.CanonicalPatchID,
		PriorFilePatchIDs:     first.FilePatchIDs,
		PriorConclusion:       "success",
	})
	if err != nil {
		t.Fatalf("no-op rebase RunWithState: %v", err)
	}
	if !second.NoOpRebase {
		t.Fatalf("expected NoOpRebase=true (first=%s second=%s)", first.CanonicalPatchID, second.CanonicalPatchID)
	}
	if second.Report.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("outcome = %q, want %q", second.Report.Outcome, prgate.OutcomeSuccess)
	}
	if _, statErr := os.Stat(marker); !os.IsNotExist(statErr) {
		t.Fatal("expected devcouncil binary NOT to be invoked on no-op rebase")
	}
}

func TestCLIRunnerForcePushRebaseRecoversExactChangedFileSubset(t *testing.T) {
	fx := newGitHTTPFixture(t, "")
	base1SHA := fx.commitFile("root.txt", "init\n", "base1")
	runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", base1SHA)
	fx.commitFile("f1.go", "package p\nfunc F1() int { return 1 }\n", "add f1")
	fx.commitFile("f2.go", "package p\nfunc F2() int { return 2 }\n", "add f2")
	fx.commitFile("f3.go", "package p\nfunc F3() int { return 3 }\n", "add f3")
	head1SHA := fx.commitFile("f4.go", "package p\nfunc F4() int { return 4 }\n", "add f4")
	fx.pushAll()

	marker := filepath.Join(t.TempDir(), "invocations.log")
	scopeOut := filepath.Join(t.TempDir(), "scope.json")
	runner := &CLIRunner{
		DevCouncilBin: writeRecordingFakeDevCouncil(t, marker, scopeOut),
		Timeout:       30 * time.Second,
	}

	first, err := runner.RunWithState(context.Background(), RunRequest{
		Owner:    "acme",
		Repo:     "widget",
		CloneURL: fx.cloneURL,
		BaseSHA:  base1SHA,
		HeadSHA:  head1SHA,
	})
	if err != nil {
		t.Fatalf("first RunWithState: %v", err)
	}
	if len(first.FilePatchIDs) != 4 {
		t.Fatalf("expected 4 file patch IDs, got %d (%v)", len(first.FilePatchIDs), first.FilePatchIDs)
	}

	// Advance main, rebase feature onto new main, and edit ONLY f3.go.
	runGit(t, fx.workDir, "checkout", "--quiet", "main")
	base2SHA := fx.commitFile("main_only.txt", "main change\n", "main update")
	runGit(t, fx.workDir, "checkout", "--quiet", "feature")
	runGit(t, fx.workDir, "rebase", "--quiet", "main")
	head2SHA := fx.commitFile("f3.go", "package p\nfunc F3() int { return 33 }\n", "fix typo in f3.go")
	runGit(t, fx.workDir, "push", "--quiet", "--force", fx.bareDir, "main", "feature")

	// Use an unreachable SHA for LastReviewedSHA (simulating GC'd force-pushed commit).
	const unreachableOldSHA = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"
	second, err := runner.RunWithState(context.Background(), RunRequest{
		Owner:                 "acme",
		Repo:                  "widget",
		CloneURL:              fx.cloneURL,
		BaseSHA:               base2SHA,
		HeadSHA:               head2SHA,
		LastReviewedSHA:       unreachableOldSHA,
		BeforeSHA:             unreachableOldSHA,
		PriorCanonicalPatchID: first.CanonicalPatchID,
		PriorFilePatchIDs:     first.FilePatchIDs,
		PriorConclusion:       "success",
	})
	if err != nil {
		t.Fatalf("force-push RunWithState: %v", err)
	}
	if second.NoOpRebase {
		t.Fatal("expected force-push with edit in f3.go not to be skipped as no-op")
	}
	if !slices.Equal(second.ReviewedFiles, []string{"f3.go"}) {
		t.Fatalf("ReviewedFiles = %v, want [f3.go]", second.ReviewedFiles)
	}
	scopeRaw, err := os.ReadFile(scopeOut)
	if err != nil {
		t.Fatalf("read scope output: %v", err)
	}
	var gotScope []string
	if err := json.Unmarshal(scopeRaw, &gotScope); err != nil {
		t.Fatalf("unmarshal DEVCOUNCIL_SCOPE_FILES (%q): %v", string(scopeRaw), err)
	}
	if !slices.Equal(gotScope, []string{"f3.go"}) {
		t.Fatalf("DEVCOUNCIL_SCOPE_FILES = %v, want [f3.go]", gotScope)
	}
}
