package prgateapp

import (
	"context"
	"encoding/base64"
	"fmt"
	"net/http"
	"net/http/cgi"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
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

// writeFakeDCVerify creates an executable shell script outside repoDir that:
//  1. verifies token and askpass.sh were purged from workDir before execution,
//  2. verifies no partial-clone promisor remote is configured in the repo,
//  3. returns a clean dcverify schema v2 JSON reply.
func writeFakeDCVerify(t *testing.T, counterPath string) string {
	t.Helper()
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "dcverify")
	counterSnippet := ""
	if counterPath != "" {
		counterSnippet = fmt.Sprintf("printf 'x\\n' >> %q\n", counterPath)
	}
	script := fmt.Sprintf(`#!/bin/sh
set -eu
%srepo=""
while [ $# -gt 0 ]; do
  case "$1" in
    --root) repo="$2"; shift 2 ;;
    *) shift ;;
  esac
done
if [ -n "$repo" ]; then
  work_dir="$(dirname "$repo")"
  if [ -e "$work_dir/token" ] || [ -e "$work_dir/askpass.sh" ]; then
    echo "auth files were not purged before dcverify ran" >&2
    exit 3
  fi
  if git -C "$repo" config --local --get-regexp 'promisor|partialclonefilter' >/dev/null 2>&1; then
    echo "unexpected partial-clone promisor config found" >&2
    exit 4
  fi
fi
cat >/dev/null
cat <<'EOF'
{"ok":true,"schema_version":2,"files":0,"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":true,"in_scope":[],"orphans":[],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"coverage_warnings":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]},"stub_ast_degraded":[],"binary_scan_degraded":[]}
EOF
`, counterSnippet)
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake dcverify: %v", err)
	}
	return binPath
}

// writeFakeDevCouncil creates a deprecated stub executable for tests that still
// populate CLIRunner.DevCouncilBin to verify backward compatibility.
func writeFakeDevCouncil(t *testing.T) string {
	t.Helper()
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "devcouncil")
	if err := os.WriteFile(binPath, []byte("#!/bin/sh\necho 'devcouncil subprocess should not be spawned' >&2\nexit 99\n"), 0o755); err != nil {
		t.Fatalf("write fake devcouncil: %v", err)
	}
	return binPath
}

// writeFakeDevMap creates an executable shell script outside repoDir that
// passes capability probing, succeeds on `build`, and emits a clean
// `dc.prgate_bundle/v1` JSON payload on `prgate-bundle`.
func writeFakeDevMap(t *testing.T, counterPath string) string {
	t.Helper()
	binDir := t.TempDir()
	binPath := filepath.Join(binDir, "devmap")
	counterSnippet := ""
	if counterPath != "" {
		counterSnippet = fmt.Sprintf("printf '%%s\\n' \"$subcmd\" >> %q\n", counterPath)
	}
	script := fmt.Sprintf(`#!/bin/sh
set -eu
subcmd=""
is_help=0
since="base"
head="head"
changed=""
for arg in "$@"; do
  case "$arg" in
    --help) is_help=1 ;;
    --since=*) since="${arg#--since=}" ;;
    --head=*) head="${arg#--head=}" ;;
    --changed-file=*)
      f="${arg#--changed-file=}"
      if [ -n "$changed" ]; then changed="$changed,"; fi
      changed="$changed{\"path\":\"$f\",\"status\":{\"kind\":\"modified\"}}"
      ;;
    manifest|build|prgate-bundle) subcmd="$arg" ;;
  esac
done
if [ "$subcmd" = "manifest" ] && [ "$is_help" = "1" ]; then
  echo "Usage: devmap manifest --graph-output <PATH>"
  exit 0
fi
%scase "$subcmd" in
  build)
    echo '{"ok":true}'
    ;;
  prgate-bundle)
    cat <<EOF
{"schema":"dc.prgate_bundle/v1","generation_id":1,"indexed_head":"$head","blast":{"change":"$since..$head","complete":true,"changed_files":[$changed],"seeds":[],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]},"blast_error":null,"diff_check":{"change":"$since..$head","base_sha":"$since","head_sha":"$head","complete":true,"findings":[],"degraded":[]},"diff_check_error":null,"breaking_check":{"schema":"dc.breaking_check/v1","base_sha":"$since","head_sha":"$head","verdict":"pass","findings":[],"degraded":[],"cache_stats":{"extractor_mode":"ast"}},"breaking_check_error":null,"diagnostics":{"schema_version":1,"generation_id":1,"resolution":{},"dead":{"total":0,"items":[]},"unwired":{"total":0,"items":[]},"clones":{"groups":{"total":0,"items":[]}},"graph_intel":{"cycles":0,"hotspots_computed":true}},"diagnostics_error":null,"previews":[],"previews_error":null,"shape_check":null,"shape_check_error":null,"access_provenance":null,"access_provenance_error":null}
EOF
    ;;
  *)
    echo "unexpected devmap subcommand: $*" >&2
    exit 1
    ;;
esac
`, counterSnippet)
	if err := os.WriteFile(binPath, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return binPath
}

func TestCLIRunnerDeepenShallowFetchMergeBase(t *testing.T) {
	fakeDCVerify := writeFakeDCVerify(t, "")
	fakeDevMap := writeFakeDevMap(t, "")

	t.Run("single_commit_PR", func(t *testing.T) {
		fx := newGitHTTPFixture(t, "")
		baseSHA := fx.commitN(3, "main")
		runGit(t, fx.workDir, "checkout", "--quiet", "-b", "feature", baseSHA)
		headSHA := fx.commitFile("feature.txt", "one\n", "single PR commit")
		fx.pushAll()

		runner := &CLIRunner{DCVerifyBin: fakeDCVerify, DevMapBin: fakeDevMap, Timeout: 30 * time.Second}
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

		runner := &CLIRunner{DCVerifyBin: fakeDCVerify, DevMapBin: fakeDevMap, Timeout: 30 * time.Second}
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

		runner := &CLIRunner{DCVerifyBin: fakeDCVerify, DevMapBin: fakeDevMap, Timeout: 30 * time.Second}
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

		runner := &CLIRunner{DCVerifyBin: fakeDCVerify, DevMapBin: fakeDevMap, Timeout: 30 * time.Second}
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
		runner := &CLIRunner{DCVerifyBin: fakeDCVerify, DevMapBin: fakeDevMap, Timeout: 30 * time.Second}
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
			DCVerifyBin:       fakeDCVerify,
			DevMapBin:         fakeDevMap,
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
			DCVerifyBin:       fakeDCVerify,
			DevMapBin:         fakeDevMap,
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
			DCVerifyBin:       fakeDCVerify,
			DevMapBin:         fakeDevMap,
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
