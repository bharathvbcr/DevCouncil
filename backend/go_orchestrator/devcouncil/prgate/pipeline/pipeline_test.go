package pipeline

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func setupTestGitRepo(t *testing.T) (root, baseSHA, headSHA string) {
	t.Helper()
	root = t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = root
		cmd.Env = append(os.Environ(),
			"GIT_CONFIG_NOSYSTEM=1",
			"GIT_CONFIG_GLOBAL=/dev/null",
			"GIT_AUTHOR_NAME=Test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=Test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "--quiet", "-b", "main")
	if err := os.WriteFile(filepath.Join(root, "app.go"), []byte("package app\n\nfunc Hello() int { return 1 }\n"), 0o644); err != nil {
		t.Fatalf("write base file: %v", err)
	}
	runGit("add", "app.go")
	runGit("commit", "--quiet", "-m", "base")
	baseSHA = runGit("rev-parse", "HEAD")

	if err := os.WriteFile(filepath.Join(root, "app.go"), []byte("package app\n\nfunc Hello() int { return 2 }\n"), 0o644); err != nil {
		t.Fatalf("write head file: %v", err)
	}
	runGit("add", "app.go")
	runGit("commit", "--quiet", "-m", "head")
	headSHA = runGit("rev-parse", "HEAD")
	return root, baseSHA, headSHA
}

func writeFakeDCVerifyScript(t *testing.T, counterPath, findingsJSON string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	if findingsJSON == "" {
		findingsJSON = "[]"
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "dcverify")
	counterSnippet := ""
	if counterPath != "" {
		counterSnippet = fmt.Sprintf("printf '1\\n' >> %q\n", counterPath)
	}
	script := fmt.Sprintf(`#!/bin/sh
set -eu
%scat >/dev/null
cat <<'EOF'
{"ok":true,"schema_version":2,"files":0,"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":true,"in_scope":[],"orphans":[],"untouched_planned":[],"findings":%s,"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"coverage_warnings":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]},"stub_ast_degraded":[],"binary_scan_degraded":[]}
EOF
`, counterSnippet, findingsJSON)
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake dcverify: %v", err)
	}
	return bin
}

func writeFakeDevMapScript(t *testing.T, counterPath string, failBundle bool) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	counterSnippet := ""
	if counterPath != "" {
		counterSnippet = fmt.Sprintf("printf '%%s\\n' \"$1\" >> %q\n", counterPath)
	}
	bundleAction := `cat <<EOF
{"schema":"dc.prgate_bundle/v1","generation_id":1,"indexed_head":"$head","blast":{"change":"$since..$head","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.Hello","start_line":3,"end_line":3}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]},"blast_error":null,"diff_check":{"change":"$since..$head","base_sha":"$since","head_sha":"$head","complete":true,"findings":[],"degraded":[]},"diff_check_error":null,"breaking_check":{"schema":"dc.breaking_check/v1","base_sha":"$since","head_sha":"$head","verdict":"pass","findings":[],"degraded":[],"cache_stats":{"extractor_mode":"ast"}},"breaking_check_error":null,"diagnostics":{"schema_version":1,"generation_id":1,"resolution":{},"dead":{"total":0,"items":[]},"unwired":{"total":0,"items":[]},"clones":{"groups":{"total":0,"items":[]}},"graph_intel":{"cycles":0,"hotspots_computed":true}},"diagnostics_error":null,"previews":[],"previews_error":null,"shape_check":null,"shape_check_error":null,"access_provenance":null,"access_provenance_error":null}
EOF`
	if failBundle {
		bundleAction = `echo "simulated prgate-bundle failure" >&2; exit 1`
	}
	script := fmt.Sprintf(`#!/bin/sh
set -eu
subcmd=""
is_help=0
since="base"
head="head"
for arg in "$@"; do
  case "$arg" in
    --help) is_help=1 ;;
    --since=*) since="${arg#--since=}" ;;
    --head=*) head="${arg#--head=}" ;;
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
    %s
    ;;
  *)
    echo "unexpected devmap command: $*" >&2
    exit 1
    ;;
esac
`, counterSnippet, bundleAction)
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return bin
}

func countLines(t *testing.T, path string) int {
	t.Helper()
	b, err := os.ReadFile(path)
	if os.IsNotExist(err) {
		return 0
	}
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	trimmed := strings.TrimSpace(string(b))
	if trimmed == "" {
		return 0
	}
	return len(strings.Split(trimmed, "\n"))
}

func TestRunSinglePassVerificationAndDevMapBundle(t *testing.T) {
	root, baseSHA, headSHA := setupTestGitRepo(t)
	dcverifyCount := filepath.Join(t.TempDir(), "dcverify.count")
	devmapCount := filepath.Join(t.TempDir(), "devmap.count")

	gitSess, err := proc.NewGitSession(root)
	if err != nil {
		t.Fatalf("NewGitSession: %v", err)
	}

	res := Run(context.Background(), Options{
		Root:        root,
		BaseSHA:     baseSHA,
		HeadSHA:     headSHA,
		Mode:        "enforce",
		DCVerifyBin: writeFakeDCVerifyScript(t, dcverifyCount, ""),
		DevMapBin:   writeFakeDevMapScript(t, devmapCount, false),
		BuildIndex:  true,
		Timeout:     30 * time.Second,
		Git:         gitSess,
	})

	if res.MergeBaseSHA != baseSHA {
		t.Fatalf("MergeBaseSHA = %q, want %q", res.MergeBaseSHA, baseSHA)
	}
	if res.Report.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("Outcome = %q, want %q (degraded=%+v findings=%+v)", res.Report.Outcome, prgate.OutcomeSuccess, res.Report.Degraded, res.Report.Findings)
	}
	if res.Report.ExitCode != prgate.ExitPass {
		t.Fatalf("ExitCode = %d, want %d", res.Report.ExitCode, prgate.ExitPass)
	}
	if !res.Range.Passed {
		t.Fatalf("Range.Passed = false, want true")
	}
	if len(res.Range.ChangedFiles) != 1 || res.Range.ChangedFiles[0] != "app.go" {
		t.Fatalf("Range.ChangedFiles = %v, want [app.go]", res.Range.ChangedFiles)
	}
	if got := countLines(t, dcverifyCount); got != 1 {
		t.Fatalf("dcverify invocations = %d, want 1", got)
	}
	// devmap should run build once + prgate-bundle once.
	if got := countLines(t, devmapCount); got != 2 {
		t.Fatalf("devmap invocations = %d, want 2 (build + prgate-bundle)", got)
	}
}

func TestRunParityPassingFailingDegraded(t *testing.T) {
	root, baseSHA, headSHA := setupTestGitRepo(t)
	blockingFinding := `[{"gate":"secret_scan","severity":"blocking","strength":"derived","path":"app.go","line":3,"evidence":"redacted","message":"secret detected"}]`

	cases := []struct {
		name        string
		opts        Options
		wantOutcome string
		wantExit    int
	}{
		{
			name: "passing",
			opts: Options{
				Root:        root,
				BaseSHA:     baseSHA,
				HeadSHA:     headSHA,
				Mode:        "enforce",
				DCVerifyBin: writeFakeDCVerifyScript(t, "", ""),
				DevMapBin:   writeFakeDevMapScript(t, "", false),
				BuildIndex:  false,
				Timeout:     30 * time.Second,
			},
			wantOutcome: prgate.OutcomeSuccess,
			wantExit:    prgate.ExitPass,
		},
		{
			name: "failing_blocking_finding",
			opts: Options{
				Root:        root,
				BaseSHA:     baseSHA,
				HeadSHA:     headSHA,
				Mode:        "enforce",
				DCVerifyBin: writeFakeDCVerifyScript(t, "", blockingFinding),
				DevMapBin:   writeFakeDevMapScript(t, "", false),
				BuildIndex:  false,
				Timeout:     30 * time.Second,
			},
			wantOutcome: prgate.OutcomeFailure,
			wantExit:    prgate.ExitFail,
		},
		{
			name: "degraded_devmap_failure",
			opts: Options{
				Root:        root,
				BaseSHA:     baseSHA,
				HeadSHA:     headSHA,
				Mode:        "enforce",
				DCVerifyBin: writeFakeDCVerifyScript(t, "", ""),
				DevMapBin:   writeFakeDevMapScript(t, "", true),
				BuildIndex:  false,
				Timeout:     30 * time.Second,
			},
			wantOutcome: prgate.OutcomeError,
			wantExit:    prgate.ExitError,
		},
		{
			name: "degraded_missing_dcverify_fail_closed",
			opts: Options{
				Root:        root,
				BaseSHA:     baseSHA,
				HeadSHA:     headSHA,
				Mode:        "enforce",
				DCVerifyBin: filepath.Join(t.TempDir(), "nonexistent-dcverify"),
				DevMapBin:   writeFakeDevMapScript(t, "", false),
				BuildIndex:  false,
				Timeout:     30 * time.Second,
			},
			wantOutcome: prgate.OutcomeError,
			wantExit:    prgate.ExitError,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			resA := Run(context.Background(), tc.opts)
			resB := Run(context.Background(), tc.opts)

			if resA.Report.Outcome != tc.wantOutcome {
				t.Fatalf("Outcome = %q, want %q", resA.Report.Outcome, tc.wantOutcome)
			}
			if resA.Report.ExitCode != tc.wantExit {
				t.Fatalf("ExitCode = %d, want %d", resA.Report.ExitCode, tc.wantExit)
			}

			jsonA, err := json.Marshal(resA.Report)
			if err != nil {
				t.Fatalf("marshal resA: %v", err)
			}
			jsonB, err := json.Marshal(resB.Report)
			if err != nil {
				t.Fatalf("marshal resB: %v", err)
			}
			if string(jsonA) != string(jsonB) {
				t.Fatalf("non-deterministic report JSON:\nA: %s\nB: %s", jsonA, jsonB)
			}
		})
	}
}

func TestEnsureOutsideRepoRejectsInRepoBinary(t *testing.T) {
	root, baseSHA, headSHA := setupTestGitRepo(t)
	inRepoBin := filepath.Join(root, "evil-dcverify")
	if err := os.WriteFile(inRepoBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("write in-repo bin: %v", err)
	}
	if err := EnsureOutsideRepo(root, inRepoBin, "dcverify"); err == nil {
		t.Fatalf("expected EnsureOutsideRepo to reject in-repo binary %q", inRepoBin)
	}

	res := Run(context.Background(), Options{
		Root:        root,
		BaseSHA:     baseSHA,
		HeadSHA:     headSHA,
		Mode:        "enforce",
		DCVerifyBin: inRepoBin,
		DevMapBin:   writeFakeDevMapScript(t, "", false),
		Timeout:     15 * time.Second,
	})
	if res.Report.Outcome != prgate.OutcomeError || res.Report.ExitCode != prgate.ExitError {
		t.Fatalf("expected fail-closed error for in-repo dcverify, got outcome=%q exit=%d", res.Report.Outcome, res.Report.ExitCode)
	}
	if !res.Range.RigorError {
		t.Fatalf("expected Range.RigorError=true for in-repo dcverify")
	}
}

func TestRunTerminatesStalledChildWithinTimeout(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("unix process group test")
	}
	root, baseSHA, headSHA := setupTestGitRepo(t)
	pidFile := filepath.Join(t.TempDir(), "stalled.pid")
	stallDir := t.TempDir()
	stalledDCVerify := filepath.Join(stallDir, "dcverify")
	script := fmt.Sprintf("#!/bin/sh\necho $$ > %q\nexec sleep 30\n", pidFile)
	if err := os.WriteFile(stalledDCVerify, []byte(script), 0o755); err != nil {
		t.Fatalf("write stalled dcverify: %v", err)
	}

	start := time.Now()
	res := Run(context.Background(), Options{
		Root:        root,
		BaseSHA:     baseSHA,
		HeadSHA:     headSHA,
		Mode:        "enforce",
		DCVerifyBin: stalledDCVerify,
		DevMapBin:   writeFakeDevMapScript(t, "", false),
		Timeout:     600 * time.Millisecond,
	})
	elapsed := time.Since(start)

	if elapsed > 6*time.Second {
		t.Fatalf("pipeline did not terminate stalled dcverify within bounded timeout: elapsed=%s", elapsed)
	}
	if res.Report.Outcome != prgate.OutcomeError {
		t.Fatalf("Outcome = %q, want %q on stalled child", res.Report.Outcome, prgate.OutcomeError)
	}

	if rawPID, err := os.ReadFile(pidFile); err == nil {
		if pid, convErr := strconv.Atoi(strings.TrimSpace(string(rawPID))); convErr == nil && pid > 0 {
			// Give OS a brief moment to reap the killed child process.
			deadline := time.Now().Add(2 * time.Second)
			for time.Now().Before(deadline) {
				if killErr := signalProcess(pid, 0); killErr != nil {
					break
				}
				time.Sleep(25 * time.Millisecond)
			}
			if killErr := signalProcess(pid, 0); killErr == nil {
				_ = signalProcess(pid, syscall.SIGKILL)
				t.Fatalf("stalled child process pid=%d is still alive after timeout", pid)
			}
		}
	}
}

func writeFakeDevMapBundlePreviewsErrorScript(t *testing.T, previewsErrMsg string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	errJSON, err := json.Marshal(previewsErrMsg)
	if err != nil {
		t.Fatalf("marshal previews_error: %v", err)
	}
	script := fmt.Sprintf(`#!/bin/sh
set -eu
subcmd=""
is_help=0
since="base"
head="head"
for arg in "$@"; do
  case "$arg" in
    --help) is_help=1 ;;
    --since=*) since="${arg#--since=}" ;;
    --head=*) head="${arg#--head=}" ;;
    manifest|build|prgate-bundle) subcmd="$arg" ;;
  esac
done
if [ "$subcmd" = "manifest" ] && [ "$is_help" = "1" ]; then
  echo "Usage: devmap manifest --graph-output <PATH>"
  exit 0
fi
case "$subcmd" in
  build)
    echo '{"ok":true}'
    ;;
  prgate-bundle)
    cat <<EOF
{"schema":"dc.prgate_bundle/v1","generation_id":1,"indexed_head":"$head","blast":{"change":"$since..$head","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.Hello","start_line":3,"end_line":3}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]},"blast_error":null,"diff_check":{"change":"$since..$head","base_sha":"$since","head_sha":"$head","complete":true,"findings":[],"degraded":[]},"diff_check_error":null,"breaking_check":{"schema":"dc.breaking_check/v1","base_sha":"$since","head_sha":"$head","verdict":"pass","findings":[],"degraded":[],"cache_stats":{"extractor_mode":"ast"}},"breaking_check_error":null,"diagnostics":{"schema_version":1,"generation_id":1,"resolution":{},"dead":{"total":0,"items":[]},"unwired":{"total":0,"items":[]},"clones":{"groups":{"total":0,"items":[]}},"graph_intel":{"cycles":0,"hotspots_computed":true}},"diagnostics_error":null,"previews":null,"previews_error":%s,"shape_check":null,"shape_check_error":null,"access_provenance":null,"access_provenance_error":null}
EOF
    ;;
  *)
    echo "unexpected devmap command: $*" >&2
    exit 1
    ;;
esac
`, string(errJSON))
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake devmap: %v", err)
	}
	return bin
}

func TestRunPropagatesBundlePreviewsError(t *testing.T) {
	root, baseSHA, headSHA := setupTestGitRepo(t)
	rawErrSentinel := "RAW_PREVIEW_WORKER_CRASH_SENTINEL /internal/secret.go"

	res := Run(context.Background(), Options{
		Root:        root,
		BaseSHA:     baseSHA,
		HeadSHA:     headSHA,
		Mode:        "enforce",
		DCVerifyBin: writeFakeDCVerifyScript(t, "", ""),
		DevMapBin:   writeFakeDevMapBundlePreviewsErrorScript(t, rawErrSentinel),
		BuildIndex:  false,
		Timeout:     30 * time.Second,
	})

	if res.Report.Outcome != prgate.OutcomeError {
		t.Fatalf("Outcome = %q, want %q (degraded=%+v checks=%+v)", res.Report.Outcome, prgate.OutcomeError, res.Report.Degraded, res.Report.Checks)
	}
	if res.Report.ExitCode != prgate.ExitError {
		t.Fatalf("ExitCode = %d, want %d", res.Report.ExitCode, prgate.ExitError)
	}

	foundDegraded := false
	for _, d := range res.Report.Degraded {
		if d.Code == "preview_unavailable" {
			foundDegraded = true
			break
		}
	}
	if !foundDegraded {
		t.Fatalf("expected preview_unavailable in Report.Degraded, got %+v", res.Report.Degraded)
	}

	foundCheck := false
	for _, c := range res.Report.Checks {
		if c.Name == "devmap_preview" {
			foundCheck = true
			if c.Status != "not_run" || c.Reason != "preview_unavailable" {
				t.Fatalf("devmap_preview check = %+v, want status=not_run reason=preview_unavailable", c)
			}
		}
	}
	if !foundCheck {
		t.Fatalf("expected devmap_preview check in Report.Checks, got %+v", res.Report.Checks)
	}

	foundGate := false
	for _, g := range res.Report.GatesRun {
		if g == "devmap_preview" {
			foundGate = true
			break
		}
	}
	if !foundGate {
		t.Fatalf("expected devmap_preview in Report.GatesRun, got %v", res.Report.GatesRun)
	}

	js, err := prgate.RenderJSON(res.Report)
	if err != nil {
		t.Fatalf("RenderJSON: %v", err)
	}
	if strings.Contains(string(js), "RAW_PREVIEW_WORKER_CRASH_SENTINEL") || strings.Contains(string(js), "/internal/secret.go") {
		t.Fatalf("Report JSON leaked raw previews_error text:\n%s", js)
	}
}

// The context ends while dcverify runs, after the git reads and before the
// claims stage: a configured check that never ran must not read as unconfigured.
func TestRunExpiredContextLeavesCollisionCheckNotRun(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	root, baseSHA, headSHA := setupTestGitRepo(t)
	dir := t.TempDir()
	started := filepath.Join(dir, "started")
	dcverify := filepath.Join(dir, "dcverify")
	script := fmt.Sprintf("#!/bin/sh\n: > %q\nexec sleep 30\n", started)
	if err := os.WriteFile(dcverify, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	go func() {
		for ctx.Err() == nil {
			if _, err := os.Stat(started); err == nil {
				cancel()
				return
			}
			time.Sleep(10 * time.Millisecond)
		}
	}()
	res := Run(ctx, Options{
		Root:            root,
		BaseSHA:         baseSHA,
		HeadSHA:         headSHA,
		Mode:            "enforce",
		DCVerifyBin:     dcverify,
		DevMapBin:       writeFakeDevMapScript(t, "", false),
		CheckCollisions: true,
		Timeout:         time.Minute,
	})
	if res.RangeGitErr != nil {
		t.Fatalf("context ended before the claims stage: %v", res.RangeGitErr)
	}
	for _, c := range res.Report.Checks {
		if c.Name == "symbol_collisions" {
			if c.Status != "not_run" {
				t.Fatalf("symbol_collisions = %+v, want not_run", c)
			}
			return
		}
	}
	t.Fatalf("no symbol_collisions check in %+v", res.Report.Checks)
}
