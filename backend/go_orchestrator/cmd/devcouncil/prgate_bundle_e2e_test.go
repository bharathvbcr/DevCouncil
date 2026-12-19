package main

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
)

func TestPRGateBundle_SingleProcessExecution(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	dir, runGit := setupPRGateRepo(t)
	writeRepoFile(t, dir, "app.go", "package app\n\nfunc Run() int { return 1 }\n")
	writeRepoFile(t, dir, "app_test.go", "package app\n\nimport \"testing\"\n\nfunc TestRun(t *testing.T) { _ = Run() }\n")
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	writeRepoFile(t, dir, "app.go", "package app\n\nfunc Run() int { return 2 }\n")
	runGit("add", ".")
	runGit("commit", "-m", "head")
	headSHA := runGit("rev-parse", "HEAD")

	invLog := filepath.Join(t.TempDir(), "invocations.log")
	binDir := t.TempDir()
	fakeBin := filepath.Join(binDir, "devmap")

	bundleJSON := `{"schema":"dc.prgate_bundle/v1","generation_id":1,"indexed_head":"` + headSHA + `","blast":{"change":"` + baseSHA + `..` + headSHA + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":3,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]},"blast_error":null,"diff_check":{"change":"` + baseSHA + `..` + headSHA + `","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","complete":true,"cancelled":false,"files_total":1,"files_checked":1,"files_skipped_non_source":0,"findings":[],"degraded":[]},"diff_check_error":null,"breaking_check":{"schema":"dc.breaking_check/v1","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","generation_id":1,"verdict":"pass","blocking_count":0,"advisory_count":0,"broken_callers_count":0,"transitive_broken_callers_count":0,"updated_callers_count":0,"route_mismatches_count":0,"api_impact_high_risk_count":0,"findings":[],"degraded":[],"cache_stats":{"range_cache_hit":false,"file_cache_hits":0,"file_cache_misses":1,"files_evaluated":1,"files_skipped_unchanged":0,"extractor_mode":"treesitter"}},"breaking_check_error":null,"diagnostics":{"schema_version":1,"generation_id":1,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}},"diagnostics_error":null,"previews":[{"path":"app.go","report":{"file_path":"app.go","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[{"symbol_name":"Run","qualified_name":"app.go::Run","kind":"function","change":"BodyChanged"}],"broken_callers":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false}},"error":null,"skipped":false}],"previews_error":null,"shape_check":{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}},"shape_check_error":null,"access_provenance":{"probed":true,"available":true,"seeds_checked":1,"seeds_omitted":0,"mutating_seeds":0,"readonly_seeds":1,"unrecorded_sites":0,"truncated_walks":0},"access_provenance_error":null}`

	script := `#!/bin/sh
echo "$*" >> "` + invLog + `"
for arg in "$@"; do
  case "$arg" in
    prgate-bundle)
      printf '%s\n' '` + bundleJSON + `'
      exit 0
      ;;
  esac
done
echo "unexpected legacy devmap call: $*" >&2
exit 1
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	jsonOut := filepath.Join(t.TempDir(), "report.json")
	rep, exitCode := evaluateAndEmitPRGate(context.Background(), prGateEvalOptions{
		Root:                  dir,
		BaseSHA:               baseSHA,
		HeadSHA:               headSHA,
		Mode:                  "enforce",
		DevmapFlag:            fakeBin,
		DCVerifyFlag:          makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify),
		AllowBuiltinRedaction: true,
		Format:                "json",
		JSONOut:               jsonOut,
		BuildIndex:            false,
		Timeout:               30 * time.Second,
		AccessProvenance:      true,
	})
	if exitCode != prgate.ExitPass {
		t.Fatalf("exitCode = %d, want %d (outcome=%s, degraded=%+v)", exitCode, prgate.ExitPass, rep.Outcome, rep.Degraded)
	}

	logBytes, err := os.ReadFile(invLog)
	if err != nil {
		t.Fatalf("read invocation log: %v", err)
	}
	lines := strings.Split(strings.TrimSpace(string(logBytes)), "\n")
	if len(lines) != 1 {
		t.Fatalf("expected exactly 1 devmap process invocation, got %d:\n%s", len(lines), string(logBytes))
	}
	if !strings.Contains(lines[0], "prgate-bundle") {
		t.Fatalf("expected prgate-bundle invocation, got: %s", lines[0])
	}
}

func TestPRGateBundle_FallbackWhenBinaryLacksSubcommand(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	dir, runGit := setupPRGateRepo(t)
	writeRepoFile(t, dir, "app.go", "package app\n\nfunc Run() int { return 1 }\n")
	writeRepoFile(t, dir, "app_test.go", "package app\n\nimport \"testing\"\n\nfunc TestRun(t *testing.T) { _ = Run() }\n")
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	writeRepoFile(t, dir, "app.go", "package app\n\nfunc Run() int { return 2 }\n")
	runGit("add", ".")
	runGit("commit", "-m", "head")
	headSHA := runGit("rev-parse", "HEAD")

	binDir := t.TempDir()
	oldBin := filepath.Join(binDir, "devmap")
	blastJSON := `{"change":"` + baseSHA + `..` + headSHA + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":3,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]}`
	script := `#!/bin/sh
while [ $# -gt 0 ]; do
  case "$1" in
    --json|--max-json-bytes=*)
      shift
      ;;
    *)
      break
      ;;
  esac
done
case "$1" in
  prgate-bundle)
    echo "error: unrecognized subcommand 'prgate-bundle'" >&2
    exit 2
    ;;
  blast)
    printf '%s\n' '` + blastJSON + `'
    exit 0
    ;;
` + prGateFakeDevmapAnalysisCases(baseSHA, headSHA) + prGateFakeDevmapRangeCases(baseSHA, headSHA) + `  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
	if err := os.WriteFile(oldBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	jsonOut := filepath.Join(t.TempDir(), "report.json")
	rep, exitCode := evaluateAndEmitPRGate(context.Background(), prGateEvalOptions{
		Root:                  dir,
		BaseSHA:               baseSHA,
		HeadSHA:               headSHA,
		Mode:                  "enforce",
		DevmapFlag:            oldBin,
		DCVerifyFlag:          makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify),
		AllowBuiltinRedaction: true,
		Format:                "json",
		JSONOut:               jsonOut,
		BuildIndex:            false,
		Timeout:               30 * time.Second,
		AccessProvenance:      false,
	})
	if exitCode != prgate.ExitPass {
		t.Fatalf("fallback exitCode = %d, want %d (outcome=%s, degraded=%+v)", exitCode, prgate.ExitPass, rep.Outcome, rep.Degraded)
	}
}

func TestPRGateBundle_IsolatesOptionalStageFailures(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	dir, runGit := setupPRGateRepo(t)
	writeRepoFile(t, dir, "app.go", "package app\n\nfunc Run() int { return 1 }\n")
	writeRepoFile(t, dir, "app_test.go", "package app\n\nimport \"testing\"\n\nfunc TestRun(t *testing.T) { _ = Run() }\n")
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	writeRepoFile(t, dir, "app.go", "package app\n\nfunc Run() int { return 2 }\n")
	runGit("add", ".")
	runGit("commit", "-m", "head")
	headSHA := runGit("rev-parse", "HEAD")

	binDir := t.TempDir()
	fakeBin := filepath.Join(binDir, "devmap")
	// shape_check, preview, and access_provenance fail/degrade, while blast,
	// diff_check, breaking_check, and diagnostics remain intact.
	bundleJSON := `{"schema":"dc.prgate_bundle/v1","generation_id":1,"indexed_head":"` + headSHA + `","blast":{"change":"` + baseSHA + `..` + headSHA + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":3,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]},"blast_error":null,"diff_check":{"change":"` + baseSHA + `..` + headSHA + `","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","complete":true,"cancelled":false,"files_total":1,"files_checked":1,"files_skipped_non_source":0,"findings":[],"degraded":[]},"diff_check_error":null,"breaking_check":{"schema":"dc.breaking_check/v1","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","generation_id":1,"verdict":"pass","blocking_count":0,"advisory_count":0,"broken_callers_count":0,"transitive_broken_callers_count":0,"updated_callers_count":0,"route_mismatches_count":0,"api_impact_high_risk_count":0,"findings":[],"degraded":[],"cache_stats":{"range_cache_hit":false,"file_cache_hits":0,"file_cache_misses":1,"files_evaluated":1,"files_skipped_unchanged":0,"extractor_mode":"treesitter"}},"breaking_check_error":null,"diagnostics":{"schema_version":1,"generation_id":1,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}},"diagnostics_error":null,"previews":[{"path":"app.go","report":null,"error":"preview timed out after 30000ms","skipped":false}],"previews_error":null,"shape_check":null,"shape_check_error":"shape scan failed","access_provenance":null,"access_provenance_error":"access timed out"}`

	script := `#!/bin/sh
printf '%s\n' '` + bundleJSON + `'
exit 0
`
	if err := os.WriteFile(fakeBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	jsonOut := filepath.Join(t.TempDir(), "report.json")
	rep, _ := evaluateAndEmitPRGate(context.Background(), prGateEvalOptions{
		Root:                  dir,
		BaseSHA:               baseSHA,
		HeadSHA:               headSHA,
		Mode:                  "enforce",
		DevmapFlag:            fakeBin,
		DCVerifyFlag:          makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify),
		AllowBuiltinRedaction: true,
		Format:                "json",
		JSONOut:               jsonOut,
		BuildIndex:            false,
		Timeout:               30 * time.Second,
		AccessProvenance:      true,
	})

	// Core blast/diff-check/breaking-check/diagnostics must NOT be lost.
	if rep.Summary.AffectedTests != 1 {
		t.Fatalf("expected blast affected tests preserved (AffectedTests=1), got %d", rep.Summary.AffectedTests)
	}
	// Degraded reasons should mention preview and shape-check, NOT blast/diff-check/breaking-check.
	var sawPreview, sawShape bool
	for _, d := range rep.Degraded {
		if strings.Contains(d.Code, "blast") || strings.Contains(d.Code, "diff_check") || strings.Contains(d.Code, "breaking") {
			t.Fatalf("core stage unexpectedly degraded: %+v", d)
		}
		if strings.Contains(d.Code, "preview") {
			sawPreview = true
		}
		if strings.Contains(d.Code, "shape") {
			sawShape = true
		}
	}
	if !sawPreview || !sawShape {
		t.Fatalf("expected isolated preview and shape degradations, got %+v", rep.Degraded)
	}
}

func findBuiltDevmapBinary(t *testing.T) string {
	t.Helper()
	candidates := []string{
		filepath.Join("..", "..", "..", "..", "rust", "target", "debug", "devmap"),
		filepath.Join("..", "..", "..", "..", "rust", "target", "release", "devmap"),
	}
	for _, rel := range candidates {
		abs, err := filepath.Abs(rel)
		if err != nil {
			continue
		}
		if info, err := os.Stat(abs); err == nil && !info.IsDir() {
			return abs
		}
	}
	return ""
}

func TestPRGateBundle_RealBinaryParityWithLegacyFallback(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script wrapper requires unix")
	}
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	realDevmap := findBuiltDevmapBinary(t)
	if realDevmap == "" {
		t.Skip("built rust devmap binary not found; skipping real-binary parity test")
	}

	dir, runGit := setupPRGateRepo(t)
	writeRepoFile(t, dir, ".gitignore", ".devcouncil/\n")
	writeRepoFile(t, dir, "pkg/lib.py", "def compute(a, b):\n    return a + b\n")
	writeRepoFile(t, dir, "pkg/caller.py", "from pkg.lib import compute\n\ndef run():\n    return compute(1, 2)\n")
	writeRepoFile(t, dir, "README.md", "# v1\n")
	runGit("add", ".")
	runGit("commit", "-m", "base")
	baseSHA := runGit("rev-parse", "HEAD")

	writeRepoFile(t, dir, "pkg/lib.py", "def compute(a, b, c):\n    return a + b + c\n")
	writeRepoFile(t, dir, "README.md", "# v2\n")
	runGit("add", ".")
	runGit("commit", "-m", "change compute signature")
	headSHA := runGit("rev-parse", "HEAD")

	// Build the DevMap SQLite index once against HEAD.
	buildCmd := exec.Command(realDevmap, "--progress", "never", "--json", "build", dir)
	buildCmd.Dir = dir
	buildCmd.Env = append(os.Environ(), "DEVMAP_AUTOSPAWN=0")
	if out, err := buildCmd.CombinedOutput(); err != nil {
		t.Fatalf("devmap build failed: %v\n%s", err, out)
	}

	// Wrapper A: delegates directly to realDevmap and counts invocations.
	bundleLog := filepath.Join(t.TempDir(), "bundle-invocations.log")
	wrapperBundle := filepath.Join(t.TempDir(), "devmap-bundle")
	scriptBundle := "#!/bin/sh\necho \"$*\" >> \"" + bundleLog + "\"\nexec env DEVMAP_AUTOSPAWN=0 \"" + realDevmap + "\" \"$@\"\n"
	if err := os.WriteFile(wrapperBundle, []byte(scriptBundle), 0o755); err != nil {
		t.Fatal(err)
	}

	// Wrapper B: rejects prgate-bundle (forcing legacy 7-stage loop) and delegates all other subcommands to realDevmap.
	legacyLog := filepath.Join(t.TempDir(), "legacy-invocations.log")
	wrapperLegacy := filepath.Join(t.TempDir(), "devmap-legacy")
	scriptLegacy := `#!/bin/sh
echo "$*" >> "` + legacyLog + `"
for arg in "$@"; do
  if [ "$arg" = "prgate-bundle" ]; then
    echo "error: unrecognized subcommand 'prgate-bundle'" >&2
    exit 2
  fi
done
exec env DEVMAP_AUTOSPAWN=0 "` + realDevmap + `" "$@"
`
	if err := os.WriteFile(wrapperLegacy, []byte(scriptLegacy), 0o755); err != nil {
		t.Fatal(err)
	}

	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)

	outDirA := t.TempDir()
	repA, exitA := evaluateAndEmitPRGate(context.Background(), prGateEvalOptions{
		Root:                  dir,
		BaseSHA:               baseSHA,
		HeadSHA:               headSHA,
		Mode:                  "enforce",
		DevmapFlag:            wrapperBundle,
		DCVerifyFlag:          dcverifyBin,
		AllowBuiltinRedaction: true,
		Format:                "json",
		JSONOut:               filepath.Join(outDirA, "report.json"),
		MarkdownOut:           filepath.Join(outDirA, "report.md"),
		SARIFOut:              filepath.Join(outDirA, "report.sarif"),
		BuildIndex:            false,
		Timeout:               60 * time.Second,
		AccessProvenance:      true,
	})

	outDirB := t.TempDir()
	repB, exitB := evaluateAndEmitPRGate(context.Background(), prGateEvalOptions{
		Root:                  dir,
		BaseSHA:               baseSHA,
		HeadSHA:               headSHA,
		Mode:                  "enforce",
		DevmapFlag:            wrapperLegacy,
		DCVerifyFlag:          dcverifyBin,
		AllowBuiltinRedaction: true,
		Format:                "json",
		JSONOut:               filepath.Join(outDirB, "report.json"),
		MarkdownOut:           filepath.Join(outDirB, "report.md"),
		SARIFOut:              filepath.Join(outDirB, "report.sarif"),
		BuildIndex:            false,
		Timeout:               60 * time.Second,
		AccessProvenance:      true,
	})

	// 1. Verify single-process execution for bundle path vs multi-process for legacy path.
	bundleLines := strings.Split(strings.TrimSpace(string(mustReadBundleFile(t, bundleLog))), "\n")
	if len(bundleLines) != 1 {
		t.Fatalf("bundle path spawned %d devmap processes (want 1):\n%s", len(bundleLines), strings.Join(bundleLines, "\n"))
	}
	legacyLines := strings.Split(strings.TrimSpace(string(mustReadBundleFile(t, legacyLog))), "\n")
	if len(legacyLines) < 2 {
		t.Fatalf("legacy fallback expected >=2 devmap processes (rejected prgate-bundle + warm mcp or cold stages), got %d:\n%s", len(legacyLines), strings.Join(legacyLines, "\n"))
	}

	// 2. Verify exact parity on ExitCode, Outcome, JSON, Markdown, and SARIF.
	if repA.ErrorCode != "" {
		t.Fatalf("unexpected error_code %q on bundle run", repA.ErrorCode)
	}
	if exitA != exitB {
		t.Fatalf("exit code mismatch: bundle=%d legacy=%d", exitA, exitB)
	}
	if repA.Outcome != repB.Outcome {
		t.Fatalf("outcome mismatch: bundle=%q legacy=%q", repA.Outcome, repB.Outcome)
	}

	jsonA := normalizeReportJSON(t, mustReadBundleFile(t, filepath.Join(outDirA, "report.json")))
	jsonB := normalizeReportJSON(t, mustReadBundleFile(t, filepath.Join(outDirB, "report.json")))
	if !bytes.Equal(jsonA, jsonB) {
		t.Fatalf("JSON report parity mismatch:\n--- bundle ---\n%s\n--- legacy ---\n%s", jsonA, jsonB)
	}

	mdA := mustReadBundleFile(t, filepath.Join(outDirA, "report.md"))
	mdB := mustReadBundleFile(t, filepath.Join(outDirB, "report.md"))
	if !bytes.Equal(mdA, mdB) {
		t.Fatalf("Markdown parity mismatch:\n--- bundle ---\n%s\n--- legacy ---\n%s", mdA, mdB)
	}

	sarifA := mustReadBundleFile(t, filepath.Join(outDirA, "report.sarif"))
	sarifB := mustReadBundleFile(t, filepath.Join(outDirB, "report.sarif"))
	if !bytes.Equal(sarifA, sarifB) {
		t.Fatalf("SARIF parity mismatch:\n--- bundle ---\n%s\n--- legacy ---\n%s", sarifA, sarifB)
	}
}

func mustReadBundleFile(t *testing.T, path string) []byte {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return b
}

func normalizeReportJSON(t *testing.T, raw []byte) []byte {
	t.Helper()
	var m map[string]any
	if err := json.Unmarshal(raw, &m); err != nil {
		t.Fatalf("unmarshal report json: %v", err)
	}
	delete(m, "generated_at")
	out, err := json.MarshalIndent(m, "", "  ")
	if err != nil {
		t.Fatalf("marshal report json: %v", err)
	}
	return out
}
