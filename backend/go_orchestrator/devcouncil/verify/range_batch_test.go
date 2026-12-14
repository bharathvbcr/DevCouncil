package verify

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
)

// fakeScanningDCVerify returns a fake dcverify client that reads stdin, checks
// its size <= gitDiffLimit, and emits a blocking stub_detected finding whenever
// the batch diff contains "TRIGGER_STUB_MARKER".
func fakeScanningDCVerify(t *testing.T) *dcverify.Client {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	bin := filepath.Join(t.TempDir(), "fake-scan-dcverify")
	script := `#!/bin/sh
TMP=$(mktemp)
trap 'rm -f "$TMP"' EXIT
cat > "$TMP"
SIZE=$(wc -c < "$TMP")
if [ "$SIZE" -gt 33554432 ]; then
  echo "diff exceeds 33554432 bytes" >&2
  exit 2
fi
if grep -q "TRIGGER_STUB_MARKER" "$TMP"; then
  printf '%s\n' '{"schema_version":2,"ok":true,"files":1,"in_scope":[],"orphans":["z_trailing.go"],"untouched_planned":[],"findings":[{"gate":"stub_detection","severity":"blocking","strength":"derived","path":"z_trailing.go","line":2,"message":"placeholder stub detected","evidence":"TRIGGER_STUB_MARKER"}],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}'
else
  printf '%s\n' '{"schema_version":2,"ok":true,"files":1,"in_scope":[],"orphans":["chunk.txt"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}'
fi
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	c := dcverify.New(bin, t.TempDir())
	c.Timeout = 15 * time.Second
	return c
}

func TestCollectRangeStateAndRunRangeBatchesOver32MiB(t *testing.T) {
	dir, git := initTestRepo(t)
	writeFile(t, dir, "README.md", "base\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	// 5 files x 10 MiB each = 50 MiB total diff (exceeds 32 MiB gitDiffLimit).
	line := strings.Repeat("a", 1023) + "\n"
	tenMiB := strings.Repeat(line, 10*1024)
	for i := 0; i < 5; i++ {
		writeFile(t, dir, fmt.Sprintf("chunk_%02d.txt", i), tenMiB)
	}
	git("add", ".")
	git("commit", "-m", "50mib clean change")
	headClean := git("rev-parse", "HEAD")

	state, err := CollectRangeState(context.Background(), dir, base, headClean)
	if err != nil {
		t.Fatalf("CollectRangeState clean 50MiB: %v", err)
	}
	if state.DiffTooLarge {
		t.Fatalf("expected DiffTooLarge=false when all batches fit, unscanned=%v", state.UnscannedPaths)
	}
	if len(state.UnscannedPaths) != 0 {
		t.Fatalf("expected 0 unscanned paths, got %v", state.UnscannedPaths)
	}
	if len(state.DiffBatches) < 2 {
		t.Fatalf("expected multiple batches for 50MiB diff, got %d", len(state.DiffBatches))
	}
	for i, b := range state.DiffBatches {
		if len(b.Diff) > gitDiffLimit {
			t.Fatalf("batch %d exceeded gitDiffLimit: %d > %d", i, len(b.Diff), gitDiffLimit)
		}
	}

	res := RunRange(context.Background(), RangeInput{
		Root:     dir,
		BaseSHA:  base,
		HeadSHA:  headClean,
		GateMode: "enforce",
		State:    state,
		Rigor:    fakeScanningDCVerify(t),
	})
	if res.Status != "verified" || !res.Passed {
		t.Fatalf("expected verified clean 50MiB range, got status=%q passed=%t degraded=%v err=%q",
			res.Status, res.Passed, res.Degraded, res.RigorErrorDetail)
	}

	// Now add a trailing file with a blocking finding past the 50 MiB mark.
	writeFile(t, dir, "z_trailing.go", "package z\n// TRIGGER_STUB_MARKER\n")
	git("add", ".")
	git("commit", "-m", "add trailing finding")
	headBlocked := git("rev-parse", "HEAD")

	stateBlocked, err := CollectRangeState(context.Background(), dir, base, headBlocked)
	if err != nil {
		t.Fatalf("CollectRangeState blocked 50MiB: %v", err)
	}
	resBlocked := RunRange(context.Background(), RangeInput{
		Root:     dir,
		BaseSHA:  base,
		HeadSHA:  headBlocked,
		GateMode: "enforce",
		State:    stateBlocked,
		Rigor:    fakeScanningDCVerify(t),
	})
	if resBlocked.Status != "blocked" || resBlocked.Passed || resBlocked.BlockingGapCount == 0 {
		t.Fatalf("expected blocked status for trailing finding in 50MiB range, got status=%q passed=%t blocking=%d",
			resBlocked.Status, resBlocked.Passed, resBlocked.BlockingGapCount)
	}
}

func TestCollectRangeStateAndRunRangeSingleFileOver32MiB(t *testing.T) {
	dir, git := initTestRepo(t)
	writeFile(t, dir, "README.md", "base\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	// Single file > 32 MiB (34 MiB) + one small file with a blocking finding.
	line := strings.Repeat("x", 1023) + "\n"
	oversized := strings.Repeat(line, 34*1024)
	writeFile(t, dir, "bundle/oversized.txt", oversized)
	writeFile(t, dir, "z_trailing.go", "package z\n// TRIGGER_STUB_MARKER\n")
	git("add", ".")
	git("commit", "-m", "oversized single file + small finding")
	head := git("rev-parse", "HEAD")

	state, err := CollectRangeState(context.Background(), dir, base, head)
	if err != nil {
		t.Fatalf("CollectRangeState single oversized: %v", err)
	}
	if len(state.UnscannedPaths) != 1 || state.UnscannedPaths[0] != "bundle/oversized.txt" {
		t.Fatalf("expected UnscannedPaths=[bundle/oversized.txt], got %v", state.UnscannedPaths)
	}
	if len(state.DiffBatches) != 1 || len(state.DiffBatches[0].Paths) != 1 || state.DiffBatches[0].Paths[0] != "z_trailing.go" {
		t.Fatalf("expected remaining small file to be batched, got %+v", state.DiffBatches)
	}

	res := RunRange(context.Background(), RangeInput{
		Root:     dir,
		BaseSHA:  base,
		HeadSHA:  head,
		GateMode: "enforce",
		State:    state,
		Rigor:    fakeScanningDCVerify(t),
	})
	if res.Passed || res.Status == "verified" {
		t.Fatalf("oversized unscanned path must never verify: status=%q passed=%t", res.Status, res.Passed)
	}
	if res.BlockingGapCount == 0 {
		t.Fatalf("expected other file's blocking finding to still be reported, got 0")
	}
	foundDegraded := false
	for _, d := range res.Degraded {
		if d.Code == DegradedDiffTooLarge && d.Path == "bundle/oversized.txt" {
			foundDegraded = true
		}
	}
	if !foundDegraded {
		t.Fatalf("expected DegradedDiffTooLarge with exact path bundle/oversized.txt, got %+v", res.Degraded)
	}
}

func TestRunRangeIntersectsRigorAppliedAcrossBatches(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fake requires unix")
	}
	// Fake dcverify that reports stub_ast_parsed_files=1 on batch 1 and 0 on batch 2,
	// so assert_free_test is only in batch 1 and must NOT survive intersection.
	counter := filepath.Join(t.TempDir(), "count")
	bin := filepath.Join(t.TempDir(), "fake-intersect-dcverify")
	script := fmt.Sprintf(`#!/bin/sh
cat >/dev/null
N=$(cat %q 2>/dev/null || echo 0)
N=$((N+1))
echo "$N" > %q
if [ "$N" -eq 1 ]; then
  printf '%%s\n' '{"schema_version":2,"ok":true,"files":1,"in_scope":[],"orphans":["a.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}'
else
  printf '%%s\n' '{"schema_version":2,"ok":true,"files":1,"in_scope":[],"orphans":["b.txt"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":0,"runner_hijack_checked":false,"lean_tcb_checked":false,"stub_ast_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[]}}'
fi
`, counter, counter)
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	client := dcverify.New(bin, t.TempDir())
	client.Timeout = 5 * time.Second

	res := RunRange(context.Background(), RangeInput{
		Root:     t.TempDir(),
		GateMode: "enforce",
		State: RangeState{
			Changed: []string{"a.go", "b.txt"},
			DiffBatches: []DiffBatch{
				{Paths: []string{"a.go"}, Diff: "diff --git a/a.go b/a.go\n+x\n"},
				{Paths: []string{"b.txt"}, Diff: "diff --git a/b.txt b/b.txt\n+y\n"},
			},
		},
		Rigor: client,
	})
	if res.Status != "verified" || !res.Passed {
		t.Fatalf("expected verified with secret_scan + stub_detection in both batches, got status=%q err=%q", res.Status, res.RigorErrorDetail)
	}
	if !hasGate(res.RigorApplied, dcverify.GateSecretScan) || !hasGate(res.RigorApplied, dcverify.GateStubDetection) {
		t.Fatalf("expected secret_scan and stub_detection in intersection, got %v", res.RigorApplied)
	}
	if hasGate(res.RigorApplied, dcverify.GateAssertFreeTest) {
		t.Fatalf("assert_free_test only ran on batch 1 and must not be in intersection: %v", res.RigorApplied)
	}
}
