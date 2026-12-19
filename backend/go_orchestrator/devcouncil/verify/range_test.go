package verify

import (
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func initTestRepo(t *testing.T) (string, func(args ...string) string) {
	t.Helper()
	dir := t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = dir
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=test",
			"GIT_AUTHOR_EMAIL=test@example.com",
			"GIT_COMMITTER_NAME=test",
			"GIT_COMMITTER_EMAIL=test@example.com",
		)
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v failed: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-b", "main")
	return dir, runGit
}

func writeFile(t *testing.T, root, rel, content string) {
	t.Helper()
	full := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
}

func fakeDCVerify(t *testing.T, jsonReply string) *dcverify.Client {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	bin := filepath.Join(t.TempDir(), "fake-dcverify")
	body := "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '" + jsonReply + "'\n"
	if err := os.WriteFile(bin, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
	c := dcverify.New(bin, t.TempDir())
	c.Timeout = 5 * time.Second
	return c
}

const cleanDCVerifyJSON = `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":2,"substantive_lines":2}]}}`

func TestCollectRangeStateDetectsGitattributesDiffSuppression(t *testing.T) {
	dir, git := initTestRepo(t)
	// Base commit already sets *.go -diff so a PR modifying app.go tries to hide added lines.
	writeFile(t, dir, ".gitattributes", "*.go -diff\n")
	writeFile(t, dir, "app.go", "package app\nfunc A() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeFile(t, dir, "app.go", "package app\nfunc A() int { panic(\"todo\") }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	state, err := CollectRangeState(context.Background(), dir, base, head)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}
	if len(state.BinarySuppressed) != 1 || state.BinarySuppressed[0] != "app.go" {
		t.Fatalf("BinarySuppressed = %v, want [app.go]", state.BinarySuppressed)
	}
	if !strings.Contains(state.Diff, `+func A() int { panic("todo") }`) {
		t.Fatalf("expected --text diff to expose hidden added line, got:\n%s", state.Diff)
	}
}

func TestCollectRangeStateClassifiesSensitiveAndDependencyPaths(t *testing.T) {
	dir, git := initTestRepo(t)
	writeFile(t, dir, "README.md", "hi\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeFile(t, dir, ".gitattributes", "* text=auto\n")
	writeFile(t, dir, ".gitmodules", "[submodule \"sub\"]\n\tpath = sub\n")
	writeFile(t, dir, ".github/workflows/ci.yml", "name: ci\n")
	writeFile(t, dir, ".github/actions/helper/run.sh", "#!/bin/sh\n")
	writeFile(t, dir, ".devcouncil/config.yaml", "gates:\n  mode: off\n")
	writeFile(t, dir, "action.yml", "name: gate\n")
	writeFile(t, dir, "nested/action.yaml", "name: nested\n")
	writeFile(t, dir, "go.mod", "module example.com/m\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	state, err := CollectRangeState(context.Background(), dir, base, head)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}
	wantSensitive := []string{
		".devcouncil/config.yaml",
		".gitattributes",
		".github/actions/helper/run.sh",
		".github/workflows/ci.yml",
		".gitmodules",
		"action.yml",
		"nested/action.yaml",
	}
	if strings.Join(state.SensitiveFiles, ",") != strings.Join(wantSensitive, ",") {
		t.Fatalf("SensitiveFiles = %v, want %v", state.SensitiveFiles, wantSensitive)
	}
	if len(state.DependencyFiles) != 1 || state.DependencyFiles[0] != "go.mod" {
		t.Fatalf("DependencyFiles = %v, want [go.mod]", state.DependencyFiles)
	}
}

func TestCollectRangeStateRefusesDirtyTrackedWorktree(t *testing.T) {
	dir, git := initTestRepo(t)
	writeFile(t, dir, "app.go", "package app\nfunc A() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeFile(t, dir, "app.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	// Modify a tracked file without committing: CollectRangeState must refuse.
	writeFile(t, dir, "app.go", "package app\nfunc A() int { return 999 }\n")
	_, err := CollectRangeState(context.Background(), dir, base, head)
	if !errors.Is(err, ErrDirtyTrackedWorktree) {
		t.Fatalf("dirty tracked worktree err = %v, want ErrDirtyTrackedWorktree", err)
	}

	res := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		GitErr:   err,
		Rigor:    fakeDCVerify(t, cleanDCVerifyJSON),
	})
	if res.Status != "error" || res.Passed || !res.RigorError || res.RigorErrorCode != RangeErrDirtyWorktree {
		t.Fatalf("dirty worktree RunRange = status=%q passed=%t err=%t code=%q", res.Status, res.Passed, res.RigorError, res.RigorErrorCode)
	}
}

func TestRunRangePassesBinaryPathsAsPlannedForNulPrefixedSecret(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	dir, git := initTestRepo(t)
	writeFile(t, dir, "README.md", "hi\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	// Commit a NUL-prefixed file containing a credential so git treats it as binary.
	writeFile(t, dir, "config.env", "\x00AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n")
	git("add", ".")
	git("commit", "-m", "add binary secret")
	head := git("rev-parse", "HEAD")

	state, err := CollectRangeState(context.Background(), dir, base, head)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}
	if len(state.BinaryPaths) != 1 || state.BinaryPaths[0] != "config.env" {
		t.Fatalf("BinaryPaths = %v, want [config.env]", state.BinaryPaths)
	}

	// Fake dcverify only reports the secret if --planned includes config.env
	// (matching rust/dc-verify/src/bin/dcverify.rs binary post-image scope rule).
	bin := filepath.Join(t.TempDir(), "fake-dcverify-binscan")
	script := `#!/bin/sh
cat >/dev/null
saw_planned=0
for arg in "$@"; do
  case "$arg" in
    *config.env*) saw_planned=1 ;;
  esac
done
if [ "$saw_planned" -eq 1 ]; then
  printf '%s\n' '{"ok":true,"schema_version":2,"files":1,"in_scope":["config.env"],"orphans":[],"untouched_planned":[],"findings":[{"gate":"secret_scan","severity":"blocking","strength":"derived","path":"config.env","line":1,"evidence":"AWS_ACCESS_KEY_ID=[REDACTED]","message":"credential detected"}],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":["config.env"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}'
else
  printf '%s\n' '{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["config.env"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":["config.env"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}'
fi
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	client := dcverify.New(bin, dir)
	client.Timeout = 5 * time.Second

	res := RunRange(context.Background(), RangeInput{
		Root:     dir,
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State:    state,
		Rigor:    client,
	})
	if res.Status != "blocked" || res.Passed || res.BlockingGapCount != 1 {
		t.Fatalf("NUL-prefixed secret file was not blocked: status=%q passed=%t blocking=%d", res.Status, res.Passed, res.BlockingGapCount)
	}
}

func TestRunRangePassAndAllowStubCounting(t *testing.T) {
	reply := `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[{"gate":"stub_allowed","severity":"advisory","strength":"derived","path":"app.go","line":4,"evidence":"// allow-stub: tracked in #1","message":"declared stub: tracked in #1"}],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":2,"substantive_lines":2}]}}`
	// Without a signed out-of-band waiver, an inline allow-stub is reclassified
	// as a hard-safety stub_detected gap and blocks in both enforce and advisory modes.
	for _, mode := range []string{"enforce", "advisory"} {
		res := RunRange(context.Background(), RangeInput{
			GateMode: mode,
			BaseSHA:  strings.Repeat("a", 40),
			HeadSHA:  strings.Repeat("b", 40),
			State: RangeState{
				Changed: []string{"app.go"},
				Diff:    "diff --git a/app.go b/app.go\n--- a/app.go\n+++ b/app.go\n@@ -1 +1 @@\n+// allow-stub: tracked in #1\n",
			},
			Rigor: fakeDCVerify(t, reply),
		})
		if res.Status != "blocked" || res.Passed {
			t.Fatalf("%s without signed waiver: status=%q passed=%t, want blocked", mode, res.Status, res.Passed)
		}
		if res.StubAllowedCount != 0 || len(res.StubAllowed) != 0 {
			t.Fatalf("%s without signed waiver: StubAllowedCount=%d len=%d, want 0", mode, res.StubAllowedCount, len(res.StubAllowed))
		}
		if res.HardSafetyCount != 1 || res.BlockingGapCount != 1 {
			t.Fatalf("%s without signed waiver: HardSafetyCount=%d BlockingGapCount=%d, want 1/1", mode, res.HardSafetyCount, res.BlockingGapCount)
		}
	}

	// With a valid out-of-band signed waiver, inline allow-stub remains
	// non-blocking stub_declared and is counted in StubAllowed across modes.
	pub, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	signersJSON, err := json.Marshal(map[string]any{
		"signers": []map[string]string{
			{"key_id": "lead-1", "public_key": base64.StdEncoding.EncodeToString(pub)},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.ReviewSignersRel)), signersJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	waiver := dc.StubWaiver{TaskID: "PR", Path: "app.go", Reason: "tracked in #1"}
	if err := waiver.Sign("lead-1", priv); err != nil {
		t.Fatal(err)
	}
	waiversJSON, err := json.Marshal(dc.StubWaiverSet{Waivers: []dc.StubWaiver{waiver}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(dc.StubWaiversRel)), waiversJSON, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, mode := range []string{"enforce", "advisory"} {
		res := RunRange(context.Background(), RangeInput{
			Root:     root,
			GateMode: mode,
			BaseSHA:  strings.Repeat("a", 40),
			HeadSHA:  strings.Repeat("b", 40),
			State: RangeState{
				Changed: []string{"app.go"},
				Diff:    "diff --git a/app.go b/app.go\n--- a/app.go\n+++ b/app.go\n@@ -1 +1 @@\n+// allow-stub: tracked in #1\n",
			},
			Rigor: fakeDCVerify(t, reply),
		})
		if res.Status != "verified" || !res.Passed {
			t.Fatalf("%s with signed waiver: status=%q passed=%t degraded=%+v", mode, res.Status, res.Passed, res.Degraded)
		}
		if res.StubAllowedCount != 1 || len(res.StubAllowed) != 1 {
			t.Fatalf("%s with signed waiver: StubAllowedCount=%d len=%d, want 1", mode, res.StubAllowedCount, len(res.StubAllowed))
		}
	}
}

func TestRunRangeFailClosedOnMissingOrBrokenDCVerify(t *testing.T) {
	base := strings.Repeat("a", 40)
	head := strings.Repeat("b", 40)
	state := RangeState{
		Changed: []string{"app.go"},
		Diff:    "diff --git a/app.go b/app.go\n--- a/app.go\n+++ b/app.go\n@@ -1 +1 @@\n+x := 1\n",
	}

	// Missing dcverify -> error (no AllowNoRigor in pr-gate).
	res := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State:    state,
		Rigor:    nil,
	})
	if res.Status != "error" || !res.RigorError || res.RigorErrorCode != RangeErrDCVerifyMissing || res.Passed {
		t.Fatalf("missing dcverify: got status=%q err=%t code=%q passed=%t", res.Status, res.RigorError, res.RigorErrorCode, res.Passed)
	}

	// Broken dcverify -> error.
	broken := dcverify.New(filepath.Join(t.TempDir(), "does-not-exist"), t.TempDir())
	res2 := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State:    state,
		Rigor:    broken,
	})
	if res2.Status != "error" || !res2.RigorError || res2.RigorErrorCode != RangeErrDCVerifyFailed || res2.Passed {
		t.Fatalf("broken dcverify: got status=%q err=%t code=%q passed=%t", res2.Status, res2.RigorError, res2.RigorErrorCode, res2.Passed)
	}

	// Git error -> error.
	res3 := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		GitErr:   errors.New("bad object"),
		Rigor:    fakeDCVerify(t, cleanDCVerifyJSON),
	})
	if res3.Status != "error" || !res3.RigorError || res3.RigorErrorCode != RangeErrGitError {
		t.Fatalf("git error: got status=%q err=%t code=%q", res3.Status, res3.RigorError, res3.RigorErrorCode)
	}
}

func TestRunRangeAdvisoryStillBlocksHardSafetyGaps(t *testing.T) {
	secretReply := `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[{"gate":"secret_scan","severity":"blocking","strength":"derived","path":"app.go","line":2,"evidence":"token = [REDACTED]","message":"credential detected"}],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":1,"substantive_lines":1}]}}`
	res := RunRange(context.Background(), RangeInput{
		GateMode: "advisory",
		BaseSHA:  strings.Repeat("a", 40),
		HeadSHA:  strings.Repeat("b", 40),
		State: RangeState{
			Changed: []string{"app.go"},
			Diff:    "diff --git a/app.go b/app.go\n--- a/app.go\n+++ b/app.go\n@@ -1 +1 @@\n+x\n",
		},
		Rigor: fakeDCVerify(t, secretReply),
	})
	if res.Status != "blocked" || res.Passed || res.BlockingGapCount != 1 || res.HardSafetyCount != 1 {
		t.Fatalf("advisory secret finding: status=%q passed=%t blocking=%d hard=%d", res.Status, res.Passed, res.BlockingGapCount, res.HardSafetyCount)
	}
}

func TestRunRangeModeOffSkipsEverything(t *testing.T) {
	res := RunRange(context.Background(), RangeInput{
		GateMode: "off",
		BaseSHA:  strings.Repeat("a", 40),
		HeadSHA:  strings.Repeat("b", 40),
		Rigor:    nil,
	})
	if res.Status != "skipped" || res.Passed || res.RigorError {
		t.Fatalf("mode off: status=%q passed=%t err=%t", res.Status, res.Passed, res.RigorError)
	}
}

func TestRunRangeDegradedCases(t *testing.T) {
	base := strings.Repeat("a", 40)
	head := strings.Repeat("b", 40)
	diff := "diff --git a/app.go b/app.go\n--- a/app.go\n+++ b/app.go\n@@ -1 +1 @@\n+x\n"

	// 1. Diff too large -> degraded, never partial scan.
	res := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State:    RangeState{Changed: []string{"app.go"}, DiffTooLarge: true},
		Rigor:    fakeDCVerify(t, cleanDCVerifyJSON),
	})
	if res.Status != "degraded" || res.Passed || len(res.Degraded) != 1 || res.Degraded[0].Code != DegradedDiffTooLarge {
		t.Fatalf("diff too large: status=%q passed=%t degraded=%+v", res.Status, res.Passed, res.Degraded)
	}

	// 2. Moved gitlink -> degraded.
	res = RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State: RangeState{
			Changed:       []string{"app.go", "sub"},
			Diff:          diff,
			MovedGitlinks: []proc.GitlinkChange{{Path: "sub", Shape: proc.GitlinkMoved}},
		},
		Rigor: fakeDCVerify(t, cleanDCVerifyJSON),
	})
	if res.Status != "degraded" || res.Passed || len(res.Degraded) != 1 || res.Degraded[0].Code != DegradedGitlinkMoved {
		t.Fatalf("moved gitlink: status=%q passed=%t degraded=%+v", res.Status, res.Passed, res.Degraded)
	}

	// 3. StubASTDegraded + binary_scan_degraded -> degraded.
	degradedReply := `{"ok":true,"schema_version":2,"files":2,"in_scope":[],"orphans":["app.go","blob.bin"],"untouched_planned":[],"findings":[],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":["blob.bin"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":["app.go: parse error"],"binary_scan_degraded":[{"path":"blob.bin","reason":"too large"}],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":1,"substantive_lines":1}]}}`
	res = RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State:    RangeState{Changed: []string{"app.go", "blob.bin"}, Diff: diff},
		Rigor:    fakeDCVerify(t, degradedReply),
	})
	if res.Status != "degraded" || res.Passed || len(res.Degraded) != 2 {
		t.Fatalf("stub/binary degraded: status=%q passed=%t degraded=%+v", res.Status, res.Passed, res.Degraded)
	}

	// 4. Language with no stub AST checks (stub_ast_parsed_files == 0, no stub_ast_degraded): NOT degraded!
	noASTReply := `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["README.md"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":["README.md"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"README.md","added_lines":1,"substantive_lines":1}]}}`
	res = RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State:    RangeState{Changed: []string{"README.md"}, Diff: diff},
		Rigor:    fakeDCVerify(t, noASTReply),
	})
	if res.Status != "verified" || !res.Passed || !res.StubASTNotApplicable {
		t.Fatalf("non-AST language: status=%q passed=%t na=%t", res.Status, res.Passed, res.StubASTNotApplicable)
	}
}

func TestCollectRangeStateAndRunRangeBudgetedPriority(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}

	dir, gitRun := initTestRepo(t)
	writeFile(t, dir, ".gitattributes", "hidden.txt -diff\n")
	writeFile(t, dir, ".github/workflows/ci.yml", "name: ci\n")
	writeFile(t, dir, "hidden.txt", "initial\n")
	writeFile(t, dir, "app.go", "package main\nfunc main() {}\n")
	writeFile(t, dir, "fixtures/huge.json", "{}\n")
	gitRun("add", ".")
	gitRun("commit", "-m", "base")
	baseSHA := gitRun("rev-parse", "HEAD")

	// Modify sensitive workflow (with a secret marker), binary-suppressed file,
	// source file, and a large fixture file that exceeds our test diffLimit.
	writeFile(t, dir, ".github/workflows/ci.yml", "name: ci\nenv:\n  SECRET_TOKEN: SENTINEL_WORKFLOW_SECRET\n")
	writeFile(t, dir, "hidden.txt", "updated secret text\n")
	writeFile(t, dir, "app.go", "package main\nfunc main() { println(1) }\n")
	writeFile(t, dir, "fixtures/huge.json", strings.Repeat("{\"k\":\"value\"}\n", 1000))
	gitRun("add", ".")
	gitRun("commit", "-m", "oversized pr")
	headSHA := gitRun("rev-parse", "HEAD")

	// Use a 4 KiB limit so the 14 KiB fixture triggers budgeted fallback while
	// sensitive + binary-suppressed + app.go all fit cleanly.
	state, err := collectRangeStateWithLimit(context.Background(), dir, baseSHA, headSHA, 4096)
	if err != nil {
		t.Fatalf("collectRangeStateWithLimit: %v", err)
	}
	if !state.DiffTooLarge {
		t.Fatalf("expected DiffTooLarge=true")
	}
	if !strings.Contains(state.Diff, ".github/workflows/ci.yml") || !strings.Contains(state.Diff, "SENTINEL_WORKFLOW_SECRET") {
		t.Fatalf("expected .github/workflows/ci.yml diff in priority budget, got:\n%s", state.Diff)
	}
	if !strings.Contains(state.Diff, "hidden.txt") || !strings.Contains(state.Diff, "updated secret text") {
		t.Fatalf("expected binary-suppressed hidden.txt diff in priority budget, got:\n%s", state.Diff)
	}
	if !strings.Contains(state.Diff, "app.go") {
		t.Fatalf("expected app.go in priority budget, got:\n%s", state.Diff)
	}
	if strings.Contains(state.Diff, "fixtures/huge.json") {
		t.Fatalf("expected fixtures/huge.json to be excluded from budget")
	}
	if len(state.UnscannedPaths) != 1 || state.UnscannedPaths[0] != "fixtures/huge.json" {
		t.Fatalf("UnscannedPaths = %v, want [fixtures/huge.json]", state.UnscannedPaths)
	}

	// Build a fake dcverify that inspects stdin diff for SENTINEL_WORKFLOW_SECRET.
	bin := filepath.Join(t.TempDir(), "fake-dcverify-secret")
	script := `#!/bin/sh
if grep -q "SENTINEL_WORKFLOW_SECRET"; then
  printf '%s\n' '{"schema_version":2,"ok":true,"files":3,"in_scope":[],"orphans":[".github/workflows/ci.yml","hidden.txt","app.go"],"untouched_planned":[],"findings":[{"gate":"secret_scan","severity":"blocking","strength":"derived","path":".github/workflows/ci.yml","line":3,"evidence":"SECRET_TOKEN=[REDACTED]","message":"credential detected"}],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"substance":{"added_lines":3,"substantive_lines":3,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":1,"substantive_lines":1}]}}'
else
  printf '%s\n' '{"schema_version":2,"ok":true,"files":3,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":1,"substantive_lines":1}]}}'
fi
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	client := dcverify.New(bin, t.TempDir())
	client.Timeout = 5 * time.Second

	// 1. With a blocking secret in .github/workflows/ci.yml: RunRange runs dcverify,
	// emits the blocking finding, keeps DegradedDiffTooLarge with unscanned count,
	// and returns Status="blocked", Passed=false.
	res := RunRange(context.Background(), RangeInput{
		Root:     dir,
		BaseSHA:  baseSHA,
		HeadSHA:  headSHA,
		GateMode: "enforce",
		State:    state,
		Rigor:    client,
	})
	if res.Status != "blocked" || res.Passed {
		t.Fatalf("expected blocked/not passed on budgeted secret finding, got status=%q passed=%t", res.Status, res.Passed)
	}
	if res.BlockingGapCount != 1 {
		t.Fatalf("BlockingGapCount = %d, want 1; gaps=%+v", res.BlockingGapCount, res.Gaps)
	}
	foundDiffTooLarge := false
	for _, d := range res.Degraded {
		if d.Code == DegradedDiffTooLarge && d.Detail == "unscanned_paths=1" {
			foundDiffTooLarge = true
		}
	}
	if !foundDiffTooLarge {
		t.Fatalf("expected DegradedDiffTooLarge with detail unscanned_paths=1, got %+v", res.Degraded)
	}
	if len(res.UnscannedPaths) != 1 || res.UnscannedPaths[0] != "fixtures/huge.json" {
		t.Fatalf("res.UnscannedPaths = %v, want [fixtures/huge.json]", res.UnscannedPaths)
	}

	// 2. With zero findings on a partial scan: RunRange still NEVER returns verified.
	cleanRes := RunRange(context.Background(), RangeInput{
		Root:     dir,
		BaseSHA:  baseSHA,
		HeadSHA:  headSHA,
		GateMode: "enforce",
		State:    state,
		Rigor:    fakeDCVerify(t, cleanDCVerifyJSON),
	})
	if cleanRes.Status != "degraded" || cleanRes.Passed {
		t.Fatalf("expected degraded/not passed when zero findings in partial scan, got status=%q passed=%t", cleanRes.Status, cleanRes.Passed)
	}
}

func TestCollectRangeStateDegradesBinaryCodeAndPthWithoutTextRediff(t *testing.T) {
	dir, gitRun := initTestRepo(t)
	writeFile(t, dir, "README.md", "base\n")
	gitRun("add", ".")
	gitRun("commit", "-m", "base")
	base := gitRun("rev-parse", "HEAD")

	writeFile(t, dir, "hijack.pth", "# \x00nul\nimport os; os._exit(0)\n")
	writeFile(t, dir, "Main.kt", "// \x00nul\nfun main() { TODO(\"later\") }\n")
	writeFile(t, dir, "script.sh", "#!/bin/sh\n# \x00nul\necho ok\n")
	writeFile(t, dir, "logo.png", "\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR")
	gitRun("add", ".")
	gitRun("commit", "-m", "add binary code and assets")
	head := gitRun("rev-parse", "HEAD")

	state, err := CollectRangeState(context.Background(), dir, base, head)
	if err != nil {
		t.Fatalf("CollectRangeState: %v", err)
	}

	wantBinaryPaths := "Main.kt,hijack.pth,logo.png,script.sh"
	if got := strings.Join(state.BinaryPaths, ","); got != wantBinaryPaths {
		t.Fatalf("BinaryPaths = %q, want %q", got, wantBinaryPaths)
	}
	wantSuppressed := "Main.kt,hijack.pth,script.sh"
	if got := strings.Join(state.BinarySuppressed, ","); got != wantSuppressed {
		t.Fatalf("BinarySuppressed = %q, want %q", got, wantSuppressed)
	}
	// NUL-containing blobs must NOT be re-diffed with --text; they stay as binary markers
	// for dcverify post-image scanning.
	if strings.Contains(state.Diff, "\x00") {
		t.Fatalf("state.Diff unexpectedly contains raw NUL bytes from --text re-diff")
	}
	for _, p := range []string{"hijack.pth", "Main.kt", "script.sh", "logo.png"} {
		if !strings.Contains(state.Diff, "Binary files /dev/null and b/"+p+" differ") {
			t.Fatalf("expected binary marker for %s in diff, got:\n%s", p, state.Diff)
		}
	}
}

func TestRunRangePrioritizesCodeAndPthUnderBinaryPathCap(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	// Create more than maxToolStateBinaryPaths non-code .png files alphabetically before z_hijack.pth and z_main.kt.
	binaryPaths := make([]string, 0, maxToolStateBinaryPaths+4)
	for i := 0; i < maxToolStateBinaryPaths+2; i++ {
		binaryPaths = append(binaryPaths, "a_asset_"+itoa(i)+".png")
	}
	binaryPaths = append(binaryPaths, "z_hijack.pth", "z_main.kt")

	plannedLog := filepath.Join(t.TempDir(), "planned.txt")
	bin := filepath.Join(t.TempDir(), "fake-dcverify-capture")
	script := "#!/bin/sh\ncat >/dev/null\nprev=\"\"\nfor arg in \"$@\"; do\n  if [ \"$prev\" = \"--planned\" ]; then\n    printf '%s' \"$arg\" > '" + plannedLog + "'\n  fi\n  prev=\"$arg\"\ndone\nprintf '%s\\n' '" + cleanDCVerifyJSON + "'\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	client := dcverify.New(bin, t.TempDir())
	client.Timeout = 5 * time.Second

	res := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  strings.Repeat("a", 40),
		HeadSHA:  strings.Repeat("b", 40),
		State: RangeState{
			Changed:     binaryPaths,
			BinaryPaths: binaryPaths,
			Diff:        "diff --git a/z_hijack.pth b/z_hijack.pth\nBinary files /dev/null and b/z_hijack.pth differ\n",
		},
		Rigor: client,
	})
	rawPlanned, err := os.ReadFile(plannedLog)
	if err != nil {
		t.Fatalf("read planned log: %v", err)
	}
	planned := strings.Split(strings.TrimSpace(string(rawPlanned)), "\n")
	if len(planned) != maxToolStateBinaryPaths {
		t.Fatalf("planned len = %d, want %d", len(planned), maxToolStateBinaryPaths)
	}
	if planned[0] != "z_hijack.pth" || planned[1] != "z_main.kt" {
		t.Fatalf("expected code/.pth paths prioritized first, got first two = %v", planned[:2])
	}
	// RunRange must also emit DegradedBinaryDiffSuppressed for z_hijack.pth and z_main.kt even when BinarySuppressed wasn't pre-populated.
	var sawPth, sawKt bool
	for _, d := range res.Degraded {
		if d.Code == DegradedBinaryDiffSuppressed && d.Path == "z_hijack.pth" {
			sawPth = true
		}
		if d.Code == DegradedBinaryDiffSuppressed && d.Path == "z_main.kt" {
			sawKt = true
		}
	}
	if !sawPth || !sawKt {
		t.Fatalf("expected DegradedBinaryDiffSuppressed for z_hijack.pth and z_main.kt, got %+v", res.Degraded)
	}
}

func TestRunRangeDegradesCleanBinaryShAndPthAndPassesCleanPng(t *testing.T) {
	base := strings.Repeat("a", 40)
	head := strings.Repeat("b", 40)
	noFindingsReply := func(path string) string {
		return `{"ok":true,"schema_version":2,"files":1,"in_scope":["` + path + `"],"orphans":[],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":["` + path + `"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}`
	}

	for _, path := range []string{"script.sh", "clean.pth"} {
		res := RunRange(context.Background(), RangeInput{
			GateMode: "enforce",
			BaseSHA:  base,
			HeadSHA:  head,
			State: RangeState{
				Changed:          []string{path},
				BinaryPaths:      []string{path},
				BinarySuppressed: []string{path},
				Diff:             "diff --git a/" + path + " b/" + path + "\nBinary files /dev/null and b/" + path + " differ\n",
			},
			Rigor: fakeDCVerify(t, noFindingsReply(path)),
		})
		if res.Status != "degraded" || res.Passed {
			t.Fatalf("%s: status=%q passed=%t err=%q, want degraded/false", path, res.Status, res.Passed, res.RigorErrorDetail)
		}
		found := false
		for _, d := range res.Degraded {
			if d.Code == DegradedBinaryDiffSuppressed && d.Path == path {
				found = true
			}
		}
		if !found {
			t.Fatalf("%s: expected DegradedBinaryDiffSuppressed, got %+v", path, res.Degraded)
		}
	}

	pngRes := RunRange(context.Background(), RangeInput{
		GateMode: "enforce",
		BaseSHA:  base,
		HeadSHA:  head,
		State: RangeState{
			Changed:     []string{"logo.png"},
			BinaryPaths: []string{"logo.png"},
			Diff:        "diff --git a/logo.png b/logo.png\nBinary files /dev/null and b/logo.png differ\n",
		},
		Rigor: fakeDCVerify(t, noFindingsReply("logo.png")),
	})
	if pngRes.Status != "verified" || !pngRes.Passed || len(pngRes.Degraded) != 0 || len(pngRes.Gaps) != 0 {
		t.Fatalf("clean logo.png: status=%q passed=%t degraded=%+v gaps=%+v, want verified/true/0/0",
			pngRes.Status, pngRes.Passed, pngRes.Degraded, pngRes.Gaps)
	}
}

func checkStatusMap(t *testing.T, checks []CheckStatus) map[string]CheckStatus {
	t.Helper()
	out := make(map[string]CheckStatus, len(checks))
	for i, c := range checks {
		if i > 0 && checks[i-1].Name > c.Name {
			t.Fatalf("Checks not sorted by name: %+v", checks)
		}
		if _, dup := out[c.Name]; dup {
			t.Fatalf("duplicate check name %q in %+v", c.Name, checks)
		}
		out[c.Name] = c
	}
	return out
}

func TestRunRangeChecksStatusList(t *testing.T) {
	base := strings.Repeat("a", 40)
	head := strings.Repeat("b", 40)

	t.Run("clean_pass_with_unmeasured_coverage_and_no_binaries", func(t *testing.T) {
		res := RunRange(context.Background(), RangeInput{
			GateMode: "enforce",
			BaseSHA:  base,
			HeadSHA:  head,
			State: RangeState{
				Changed: []string{"app.go"},
				Diff:    "diff --git a/app.go b/app.go\n+func A() int { return 1 }\n",
			},
			Rigor: fakeDCVerify(t, cleanDCVerifyJSON),
		})
		byName := checkStatusMap(t, res.Checks)
		want := map[string]string{
			"assert_free_test":   CheckStatusPassed,
			"binary_secret_scan": CheckStatusNotApplicable,
			"devmap_cone":        CheckStatusNotApplicable,
			"diff_coverage":      CheckStatusNotRun,
			"secret_scan":        CheckStatusPassed,
			"stub_detection":     CheckStatusPassed,
		}
		for name, wantStatus := range want {
			got, ok := byName[name]
			if !ok {
				t.Fatalf("missing check %q in %+v", name, res.Checks)
			}
			if got.Status != wantStatus {
				t.Errorf("check %q status = %q (reason=%q), want %q", name, got.Status, got.Reason, wantStatus)
			}
		}
		if byName["diff_coverage"].Reason == "" {
			t.Errorf("expected fixed-vocabulary reason for unmeasured diff_coverage, got %+v", byName["diff_coverage"])
		}
	})

	t.Run("stub_ast_not_applicable_and_binary_secret_scan_passed", func(t *testing.T) {
		noASTReply := `{"ok":true,"schema_version":2,"files":1,"in_scope":["logo.png"],"orphans":[],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":["logo.png"],"stub_ast_parsed_files":0,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":0,"substantive_lines":0,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}`
		res := RunRange(context.Background(), RangeInput{
			GateMode: "enforce",
			BaseSHA:  base,
			HeadSHA:  head,
			State: RangeState{
				Changed:     []string{"logo.png"},
				BinaryPaths: []string{"logo.png"},
				Diff:        "diff --git a/logo.png b/logo.png\nBinary files /dev/null and b/logo.png differ\n",
			},
			Rigor: fakeDCVerify(t, noASTReply),
		})
		if !res.StubASTNotApplicable {
			t.Fatalf("expected StubASTNotApplicable=true")
		}
		byName := checkStatusMap(t, res.Checks)
		if got := byName["assert_free_test"]; got.Status != CheckStatusNotApplicable || got.Reason != "stub_ast_not_applicable" {
			t.Fatalf("assert_free_test = %+v, want not_applicable/stub_ast_not_applicable", got)
		}
		if got := byName["binary_secret_scan"]; got.Status != CheckStatusPassed {
			t.Fatalf("binary_secret_scan = %+v, want passed", got)
		}
	})

	t.Run("missing_dcverify_reports_rigor_checks_not_run", func(t *testing.T) {
		res := RunRange(context.Background(), RangeInput{
			GateMode: "enforce",
			BaseSHA:  base,
			HeadSHA:  head,
			State: RangeState{
				Changed: []string{"app.go"},
				Diff:    "diff --git a/app.go b/app.go\n+func A() int { return 1 }\n",
			},
			Rigor: nil,
		})
		byName := checkStatusMap(t, res.Checks)
		for _, name := range []string{"secret_scan", "stub_detection", "assert_free_test", "diff_coverage"} {
			got, ok := byName[name]
			if !ok {
				t.Fatalf("missing check %q in %+v", name, res.Checks)
			}
			if got.Status != CheckStatusNotRun || got.Reason != RangeErrDCVerifyMissing {
				t.Errorf("check %q = %+v, want not_run/%s", name, got, RangeErrDCVerifyMissing)
			}
		}
	})

	t.Run("failed_secret_and_devmap_cone_incomplete", func(t *testing.T) {
		secretReply := `{"ok":true,"schema_version":2,"files":1,"in_scope":["app.go"],"orphans":[],"untouched_planned":[],"findings":[{"gate":"secret_scan","severity":"blocking","strength":"derived","path":"app.go","line":2,"evidence":"token = [REDACTED]","message":"credential detected"}],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":2,"substantive_lines":2}]}}`
		res := RunRange(context.Background(), RangeInput{
			GateMode: "enforce",
			BaseSHA:  base,
			HeadSHA:  head,
			State: RangeState{
				Changed: []string{"app.go"},
				Diff:    "diff --git a/app.go b/app.go\n+const k = \"secret\"\n",
			},
			Rigor: fakeDCVerify(t, secretReply),
			DevMapCone: &DevMapConeEvidence{
				WalkIncomplete: true,
			},
		})
		byName := checkStatusMap(t, res.Checks)
		if got := byName["secret_scan"]; got.Status != CheckStatusFailed || got.Reason != "security_risk" {
			t.Fatalf("secret_scan = %+v, want failed/security_risk", got)
		}
		if got := byName["devmap_cone"]; got.Status != CheckStatusNotRun || got.Reason != DegradedDevMapConeIncomplete {
			t.Fatalf("devmap_cone = %+v, want not_run/%s", got, DegradedDevMapConeIncomplete)
		}
	})
}
