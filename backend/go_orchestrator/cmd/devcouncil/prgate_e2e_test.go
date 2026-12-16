package main

import (
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

func setupPRGateRepo(t *testing.T) (string, func(args ...string) string) {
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
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-b", "main")
	return dir, runGit
}

func writeRepoFile(t *testing.T, root, rel, content string) {
	t.Helper()
	full := filepath.Join(root, filepath.FromSlash(rel))
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
		t.Fatal(err)
	}
}

func makeFakeDevmapForPRGate(t *testing.T, baseSHA, headSHA string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	binDir := t.TempDir()
	bin := filepath.Join(binDir, "devmap")
	blastJSON := `{"change":"` + baseSHA + `..` + headSHA + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]}`
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output PATH"
    exit 0
    ;;
  build)
    echo '{"nodes":2,"edges":1}'
    exit 0
    ;;
  status)
    echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"reader_ready":true,"query_ready":true}'
    exit 0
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
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

// prGateFakeDevmapRangeCases returns the shell case arms a fake devmap needs
// for the two range stages pr-gate requires of a real devmap: diff-check
// (PR #277: an unavailable answer is an error outcome that outranks every
// finding) and diagnostics (PR #305: an unavailable answer is a degraded
// item). Both answers are complete and clean, so a fake that includes them
// leaves the outcome to the stage the test is about. The diff-check answer
// echoes the --since revision it was asked for and the checked-out head, so it
// also fits incremental runs whose diff base is the last reviewed commit
// rather than baseSHA.
func prGateFakeDevmapRangeCases(baseSHA, headSHA string) string {
	diffCheckJSON := `{"change":"%s..%s","base_sha":"%s","head_sha":"%s","complete":true,"cancelled":false,"files_total":1,"files_checked":1,"files_skipped_non_source":0,"findings":[],"degraded":[]}`
	diagnosticsJSON := `{"schema_version":1,"generation_id":1,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
	return "  diff-check)\n    since=\"${2#--since=}\"; [ -n \"$since\" ] || since=" + baseSHA + "\n    h=$(git rev-parse HEAD 2>/dev/null) || h=" + headSHA + "\n    printf '" + diffCheckJSON + "\\n' \"$since\" \"$h\" \"$since\" \"$h\"\n    exit 0\n    ;;\n" +
		"  diagnostics)\n    printf '%s\\n' '" + diagnosticsJSON + "'\n    exit 0\n    ;;\n"
}

// prGateFakeDevmapBreakingCase returns a clean breaking-check (PR #275) arm.
func prGateFakeDevmapBreakingCase(baseSHA, headSHA string) string {
	breakingJSON := `{"schema":"dc.breaking_check/v1","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","generation_id":1,"verdict":"pass","blocking_count":0,"advisory_count":0,"broken_callers_count":0,"transitive_broken_callers_count":0,"updated_callers_count":0,"route_mismatches_count":0,"api_impact_high_risk_count":0,"findings":[],"files":[],"route_contracts":[],"degraded":[],"cache_stats":{"range_cache_hit":false,"file_cache_hits":0,"file_cache_misses":2,"files_evaluated":1,"files_skipped_unchanged":0,"extractor_mode":"treesitter"}}`
	return "  breaking-check)\n    printf '%s\\n' '" + breakingJSON + "'\n    exit 0\n    ;;\n"
}

// prGateFakeDevmapAnalysisCases returns clean answers for the per-change
// analysis stages pr-gate runs after blast: breaking-check (PR #275),
// preview and shape-check (PR #278). Each records a degraded item when it
// cannot run, so a fake that leaves them out can never reach a pass. Tests
// that exercise one of these stages write their own arm instead; sh takes the
// first matching arm, so this helper is not combined with such an arm.
func prGateFakeDevmapAnalysisCases(baseSHA, headSHA string) string {
	previewJSON := `{"file_path":"app.go","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[{"symbol_name":"Run","qualified_name":"app.go::Run","kind":"function","change":"BodyChanged"}],"broken_callers":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false}}`
	shapeCheckJSON := `{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}`
	return prGateFakeDevmapBreakingCase(baseSHA, headSHA) +
		"  preview)\n    cat >/dev/null\n    printf '%s\\n' '" + previewJSON + "'\n    exit 0\n    ;;\n" +
		"  shape-check)\n    printf '%s\\n' '" + shapeCheckJSON + "'\n    exit 0\n    ;;\n"
}

func makeFakeDCVerifyForPRGate(t *testing.T, jsonReply string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	binDir := t.TempDir()
	bin := filepath.Join(binDir, "dcverify")
	script := "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '" + jsonReply + "'\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

const (
	e2eCleanDCVerify  = `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":1,"substantive_lines":1}]}}`
	e2eSecretDCVerify = `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[{"gate":"secret_scan","severity":"blocking","strength":"derived","path":"app.go","line":2,"evidence":"key = [REDACTED]","message":"credential detected"},{"gate":"stub_detection","severity":"blocking","strength":"derived","path":"app.go","line":3,"evidence":"todo!()","message":"stub detected"}],"coverage_unmeasured":["app.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":2,"substantive_lines":2}]}}`
)

func writeTestAttestationForPRGate(t *testing.T, dir, headSHA string, targets []verify.TestTargetAttestation) string {
	t.Helper()
	att := &verify.TestAttestation{
		SchemaVersion: verify.TestAttestationSchemaVersion,
		HeadSHA:       headSHA,
		Targets:       targets,
	}
	raw, err := att.Encode()
	if err != nil {
		t.Fatalf("encode attestation: %v", err)
	}
	p := filepath.Join(dir, "attestation.json")
	if err := os.WriteFile(p, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	return p
}

func TestPRGateE2EPassAndOutputs(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	outDir := t.TempDir()
	logSHA, _, _ := verify.HashTestLogs("PASS", "")
	attPath := writeTestAttestationForPRGate(t, outDir, head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})
	jsonPath := filepath.Join(outDir, "pr-gate.json")
	mdPath := filepath.Join(outDir, "pr-gate.md")
	sarifPath := filepath.Join(outDir, "pr-gate.sarif")

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--mode", "enforce",
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--test-attestation", attPath,
		"--format", "json",
		"--json-out", jsonPath,
		"--markdown-out", mdPath,
		"--sarif-out", sarifPath,
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitPass {
		t.Fatalf("exit=%d want 0\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}

	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("stdout json: %v\n%s", err, stdout.String())
	}
	if rep.Schema != prgate.SchemaVersion || rep.Outcome != prgate.OutcomeSuccess || rep.StatusContext != prgate.StatusContext || rep.StatusState != "success" {
		t.Fatalf("report = %+v", rep)
	}
	mdBytes, err := os.ReadFile(mdPath)
	if err != nil {
		t.Fatalf("read markdown out: %v", err)
	}
	if !strings.HasPrefix(string(mdBytes), prgate.StickyMarker+"\n") {
		t.Fatalf("markdown missing sticky marker:\n%s", mdBytes)
	}
	if strings.Contains(string(mdBytes), "app.go::Run") {
		t.Fatalf("markdown leaked symbol name:\n%s", mdBytes)
	}
	sarifBytes, err := os.ReadFile(sarifPath)
	if err != nil {
		t.Fatalf("read sarif out: %v", err)
	}
	if !strings.Contains(string(sarifBytes), `"version": "2.1.0"`) {
		t.Fatalf("unexpected sarif:\n%s", sarifBytes)
	}
}

func TestPRGateE2ESingleDiagnosticsNoDuplicateStructuralFindings(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\nfunc DeadHelper() {}\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	// Run with the graph enrichment pass off (only diagnostics may read the
	// structural graph) and on (its default).
	for _, graphEnrich := range []bool{false, true} {
		t.Run("graph_enrich="+strconv.FormatBool(graphEnrich), func(t *testing.T) {
			logFile := filepath.Join(t.TempDir(), "devmap_calls.log")
			binDir := t.TempDir()
			devmapBin := filepath.Join(binDir, "devmap")
			blastJSON := `{"change":"` + base + `..` + head + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]}`
			diffCheckJSON := `{"change":"` + base + `..` + head + `","base_sha":"` + base + `","head_sha":"` + head + `","complete":true,"cancelled":false,"files_total":1,"files_checked":1,"files_skipped_non_source":0,"findings":[],"degraded":[]}`
			diagnosticsJSON := `{"schema_version":1,"generation_id":7,"resolution":"Resolved","dead":{"items":[{"name":"DeadHelper","file_path":"app.go","confidence":0.95}],"shown":1,"hidden":0,"total":1,"truncated":false,"tokens_used":12,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":["app.go"],"total":1},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
			script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
echo "$1 $2" >> "` + logFile + `"
case "$1" in
  manifest)
    if [ "$2" = "--help" ]; then
      echo "Usage: devmap manifest --graph-output PATH"
      exit 0
    fi
    echo "redundant EvaluateStructural manifest invoked: $*" >&2
    exit 99
    ;;
  build)
    echo '{"nodes":2,"edges":1}'
    exit 0
    ;;
  status)
    echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":7,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  blast)
    printf '%s\n' '` + blastJSON + `'
    exit 0
    ;;
` + prGateFakeDevmapAnalysisCases(base, head) + `  diff-check)
    printf '%s\n' '` + diffCheckJSON + `'
    exit 0
    ;;
  diagnostics)
    printf '%s\n' '` + diagnosticsJSON + `'
    exit 0
    ;;
  dead|clones)
    echo "redundant EvaluateStructural subcommand invoked: $1" >&2
    exit 99
    ;;
  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
			if err := os.WriteFile(devmapBin, []byte(script), 0o755); err != nil {
				t.Fatal(err)
			}
			dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)

			stdout, restoreOut := swapStdout(t)
			stderr, restoreErr := swapStderr(t)
			code := dispatch([]string{
				"pr-gate",
				"--repo", repo,
				"--base", base,
				"--head", head,
				"--mode", "enforce",
				"--devmap", devmapBin,
				"--dcverify", dcverifyBin,
				"--format", "json",
				"--graph-enrich=" + strconv.FormatBool(graphEnrich),
			})
			restoreErr()
			restoreOut()

			if code != prgate.ExitFail {
				t.Fatalf("exit=%d want %d (blocking unwired_file + dead_symbol)\nstderr=%s\nstdout=%s", code, prgate.ExitFail, stderr.String(), stdout.String())
			}

			var rep prgate.Report
			if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
				t.Fatalf("stdout json: %v\n%s", err, stdout.String())
			}
			if rep.Structural == nil || !rep.Structural.Available || rep.Structural.Degraded ||
				rep.Structural.GenerationID != 7 || rep.Structural.UnwiredFiles != 1 || rep.Structural.DeadSymbols != 1 {
				t.Fatalf("unexpected rep.Structural: %+v", rep.Structural)
			}
			counts := map[string]int{}
			for _, f := range rep.Findings {
				counts[f.GapType]++
			}
			if counts["unwired_file"] != 1 || counts["dead_symbol"] != 1 || len(rep.Findings) != 2 {
				t.Fatalf("expected exactly 1 unwired_file and 1 dead_symbol (no duplicates), got counts=%+v findings=%+v", counts, rep.Findings)
			}

			callsBytes, err := os.ReadFile(logFile)
			if err != nil {
				t.Fatalf("read devmap call log: %v", err)
			}
			diagCalls := 0
			deadCalls := 0
			for _, line := range strings.Split(strings.TrimSpace(string(callsBytes)), "\n") {
				fields := strings.Fields(line)
				if len(fields) == 0 {
					continue
				}
				if fields[0] == "diagnostics" {
					diagCalls++
				}
				if fields[0] == "dead" {
					deadCalls++
				}
				if (fields[0] == "dead" && !graphEnrich) || fields[0] == "clones" || (fields[0] == "manifest" && (len(fields) < 2 || fields[1] != "--help")) {
					t.Fatalf("legacy EvaluateStructural subcommand %q was called; calls:\n%s", line, string(callsBytes))
				}
			}
			// The bounded graph enrichment pass (on by default) reads `dead` once as
			// advisory context; it adds no findings (checked above). Any further
			// `dead` call would be the legacy EvaluateStructural pass.
			if graphEnrich && deadCalls > 1 {
				t.Fatalf("expected at most one enrichment dead call, got %d; calls:\n%s", deadCalls, string(callsBytes))
			}
			if diagCalls != 1 {
				t.Fatalf("expected diagnostics to be called exactly once, got %d; calls:\n%s", diagCalls, string(callsBytes))
			}
		})
	}
}

func TestPRGateE2EBlockingSecretAndStubFail(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nvar k = \"secret\"\nfunc Run() int { panic(\"todo\") }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eSecretDCVerify)

	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitFail {
		t.Fatalf("exit=%d want 1\nstdout=%s", code, stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatal(err)
	}
	if rep.Outcome != prgate.OutcomeFailure || rep.StatusState != "failure" || rep.Summary.BlockingFindings != 2 {
		t.Fatalf("report = %+v", rep)
	}
}

func TestPRGateE2EDegradedGitattributesDiffSuppression(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, ".gitattributes", "*.go -diff\n")
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)

	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitError {
		t.Fatalf("exit=%d want 2 (degraded)\nstdout=%s", code, stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatal(err)
	}
	if rep.Outcome != prgate.OutcomeError || rep.StatusState != "error" || rep.Summary.Degraded == 0 {
		t.Fatalf("expected degraded error report, got %+v", rep)
	}
}

func TestPRGateE2EHeadMismatchError(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	// 1. Checkout HEAD != --head -> exit 2 (checkout_head_mismatch).
	wrongHead := strings.Repeat("9", 40)
	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", wrongHead,
		"--format", "json",
	})
	restoreErr()
	restoreOut()
	if code != prgate.ExitError {
		t.Fatalf("checkout mismatch exit=%d want 2\nstdout=%s", code, stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatal(err)
	}
	if rep.ErrorCode != "checkout_head_mismatch" || rep.StatusState != "error" {
		t.Fatalf("report = %+v", rep)
	}

	// 2. Checkout matches --head, but devmap blast reports a different Head() -> exit 2 (blast_head_mismatch).
	devmapBin := makeFakeDevmapForPRGate(t, base, wrongHead)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	stdout2, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr2()
	restoreOut2()
	if code2 != prgate.ExitError {
		t.Fatalf("blast head mismatch exit=%d want 2\nstdout=%s", code2, stdout2.String())
	}
	var rep2 prgate.Report
	if err := json.Unmarshal(stdout2.Bytes(), &rep2); err != nil {
		t.Fatal(err)
	}
	if rep2.ErrorCode != prgate.BlastErrHeadMismatch || rep2.StatusState != "error" {
		t.Fatalf("report2 = %+v", rep2)
	}
}

func TestPRGateE2EModeOffAndUsageError(t *testing.T) {
	repo := t.TempDir()

	// Mode off -> skipped, ShouldPost=false, exit 0.
	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--mode", "off",
		"--format", "json",
	})
	restoreErr()
	restoreOut()
	if code != prgate.ExitPass {
		t.Fatalf("mode off exit=%d want 0", code)
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatal(err)
	}
	if rep.Outcome != prgate.OutcomeSkipped || rep.ShouldPost || rep.StatusState != "" {
		t.Fatalf("mode off report = %+v", rep)
	}

	// Usage error (non-40-hex --base) -> exit 64.
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", "not-a-sha",
	})
	restoreErr2()
	if code2 != prgate.ExitUsage {
		t.Fatalf("bad --base exit=%d want 64", code2)
	}
}

func TestPRGateE2ENulPrefixedBinarySecretAndDirtyWorktree(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	// Commit a NUL-prefixed secret file so git treats it as binary.
	writeRepoFile(t, repo, "config.env", "\x00AWS_ACCESS_KEY_ID=AKIAIOSFODNN7EXAMPLE\n")
	git("add", ".")
	git("commit", "-m", "add nul-prefixed secret")
	head := git("rev-parse", "HEAD")

	// Fake devmap reporting config.env as changed.
	dmDir := t.TempDir()
	devmapBin := filepath.Join(dmDir, "devmap")
	blastJSON := `{"change":"` + base + `..` + head + `","complete":true,"changed_files":[{"path":"config.env","status":{"kind":"added"}}],"seeds":[],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}`
	dmScript := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest) echo "Usage: devmap manifest --graph-output PATH"; exit 0 ;;
  build) echo '{"nodes":1,"edges":0}'; exit 0 ;;
  status) echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":1,"edge_count":0,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'; exit 0 ;;
  blast) printf '%s\n' '` + blastJSON + `'; exit 0 ;;
` + prGateFakeDevmapRangeCases(base, head) + `  *) exit 1 ;;
esac
`
	if err := os.WriteFile(devmapBin, []byte(dmScript), 0o755); err != nil {
		t.Fatal(err)
	}

	// Fake dcverify only catches the binary secret if --planned carries config.env.
	dcvDir := t.TempDir()
	dcverifyBin := filepath.Join(dcvDir, "dcverify")
	dcvScript := `#!/bin/sh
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
	if err := os.WriteFile(dcverifyBin, []byte(dcvScript), 0o755); err != nil {
		t.Fatal(err)
	}

	stdout, restoreOut := swapStdout(t)
	_, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitFail {
		t.Fatalf("NUL-prefixed binary secret exit=%d want 1\nstdout=%s", code, stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatal(err)
	}
	if rep.Outcome != prgate.OutcomeFailure || rep.Summary.BlockingFindings != 1 {
		t.Fatalf("expected failure for NUL-prefixed binary secret, got %+v", rep)
	}

	// Now dirty a tracked file in the working tree: pr-gate must fail closed with error (exit 2).
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 999 }\n")
	stdout2, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr2()
	restoreOut2()

	if code2 != prgate.ExitError {
		t.Fatalf("dirty tracked worktree exit=%d want 2\nstdout=%s", code2, stdout2.String())
	}
	var rep2 prgate.Report
	if err := json.Unmarshal(stdout2.Bytes(), &rep2); err != nil {
		t.Fatal(err)
	}
	if rep2.Outcome != prgate.OutcomeError || rep2.ErrorCode != "dirty_worktree" {
		t.Fatalf("dirty tracked worktree report = %+v", rep2)
	}
}

func findRealBinForE2E(t *testing.T, name string) string {
	t.Helper()
	candidate := filepath.Join(proc.CargoTargetDir(filepath.Join("..", "..", "..", "..", "rust")), "debug", name)
	if runtime.GOOS == "windows" {
		candidate += ".exe"
	}
	if abs, err := filepath.Abs(candidate); err == nil {
		if info, err := os.Stat(abs); err == nil && !info.IsDir() {
			return abs
		}
	}
	if p, err := exec.LookPath(name); err == nil {
		return p
	}
	return ""
}

func TestPRGateE2EEgressScrubbingAndDCRedactFailClosed(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	awsKey := "AKIA" + "IOSFODNN7EXAMPLE"
	ghpTok := "ghp_" + strings.Repeat("A1b2C3d4", 4) + "abcd"
	plantedPath := "pkg/" + awsKey + "_" + ghpTok + ".go"

	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, plantedPath, "package pkg\nfunc Stub() { panic(\"todo\") }\n")
	git("add", ".")
	git("commit", "-m", "add planted path")
	head := git("rev-parse", "HEAD")

	dmDir := t.TempDir()
	devmapBin := filepath.Join(dmDir, "devmap")
	blastJSON := `{"change":"` + base + `..` + head + `","complete":true,"changed_files":[{"path":"` + plantedPath + `","status":{"kind":"added"}}],"seeds":[],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}`
	dmScript := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest) echo "Usage: devmap manifest --graph-output PATH"; exit 0 ;;
  build) echo '{"nodes":1,"edges":0}'; exit 0 ;;
  status) echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":1,"edge_count":0,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'; exit 0 ;;
  blast) printf '%s\n' '` + blastJSON + `'; exit 0 ;;
` + prGateFakeDevmapRangeCases(base, head) + `  *) exit 1 ;;
esac
`
	if err := os.WriteFile(devmapBin, []byte(dmScript), 0o755); err != nil {
		t.Fatal(err)
	}

	dcverifyReply := `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["` + plantedPath + `"],"untouched_planned":[],"findings":[{"gate":"stub_detection","severity":"blocking","strength":"derived","path":"` + plantedPath + `","line":2,"evidence":"panic(\"todo\")","message":"stub detected"}],"coverage_unmeasured":["` + plantedPath + `"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"` + plantedPath + `","added_lines":2,"substantive_lines":2}]}}`
	dcverifyBin := makeFakeDCVerifyForPRGate(t, dcverifyReply)

	// 1. Pure-Go fallback scrubber (no --dcredact, unset DCREDACT_BIN).
	t.Setenv("DCREDACT_BIN", "")
	outDir := t.TempDir()
	jsonPath := filepath.Join(outDir, "pr-gate.json")
	mdPath := filepath.Join(outDir, "pr-gate.md")
	sarifPath := filepath.Join(outDir, "pr-gate.sarif")

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "annotations",
		"--json-out", jsonPath,
		"--markdown-out", mdPath,
		"--sarif-out", sarifPath,
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitFail {
		t.Fatalf("fallback scrub exit=%d want 1\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	for _, pair := range []struct {
		name string
		body string
	}{
		{"annotations", stdout.String()},
		{"json", mustReadFile(t, jsonPath)},
		{"markdown", mustReadFile(t, mdPath)},
		{"sarif", mustReadFile(t, sarifPath)},
	} {
		for _, secret := range []string{awsKey, ghpTok} {
			if strings.Contains(pair.body, secret) {
				t.Fatalf("%s leaked planted secret %q:\n%s", pair.name, secret, pair.body)
			}
		}
	}

	// 2. Real dcredact binary (if built) must also scrub all surfaces cleanly.
	if realDCRedact := findRealBinForE2E(t, "dcredact"); realDCRedact != "" {
		outDir2 := t.TempDir()
		mdPath2 := filepath.Join(outDir2, "pr-gate.md")
		sarifPath2 := filepath.Join(outDir2, "pr-gate.sarif")
		stdout2, restoreOut2 := swapStdout(t)
		stderr2, restoreErr2 := swapStderr(t)
		code2 := dispatch([]string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--devmap", devmapBin,
			"--dcverify", dcverifyBin,
			"--dcredact", realDCRedact,
			"--format", "annotations",
			"--markdown-out", mdPath2,
			"--sarif-out", sarifPath2,
		})
		restoreErr2()
		restoreOut2()
		if code2 != prgate.ExitFail {
			t.Fatalf("real dcredact exit=%d want 1\nstderr=%s\nstdout=%s", code2, stderr2.String(), stdout2.String())
		}
		for _, body := range []string{stdout2.String(), mustReadFile(t, mdPath2), mustReadFile(t, sarifPath2)} {
			if strings.Contains(body, awsKey) || strings.Contains(body, ghpTok) {
				t.Fatalf("real dcredact output leaked planted secret:\n%s", body)
			}
		}
	}

	// 3. Explicitly passed --dcredact that crashes MUST fail closed (exit 2)
	// and must not write output files.
	crashBin := filepath.Join(t.TempDir(), "dcredact")
	if err := os.WriteFile(crashBin, []byte("#!/bin/sh\necho crash >&2\nexit 1\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	failOutDir := t.TempDir()
	failMD := filepath.Join(failOutDir, "pr-gate.md")
	stdout3, restoreOut3 := swapStdout(t)
	_, restoreErr3 := swapStderr(t)
	code3 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--dcredact", crashBin,
		"--format", "json",
		"--markdown-out", failMD,
	})
	restoreErr3()
	restoreOut3()
	if code3 != prgate.ExitError {
		t.Fatalf("crashing --dcredact exit=%d want 2\nstdout=%s", code3, stdout3.String())
	}
	if _, err := os.Stat(failMD); !os.IsNotExist(err) {
		t.Fatalf("crashing --dcredact must not write markdown output file")
	}

	// 4. --dcredact located inside repository under analysis must be refused (exit 2).
	insideBin := filepath.Join(repo, "evil-dcredact")
	if err := os.WriteFile(insideBin, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	_, restoreOut4 := swapStdout(t)
	_, restoreErr4 := swapStderr(t)
	code4 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--dcredact", insideBin,
		"--format", "json",
	})
	restoreErr4()
	restoreOut4()
	if code4 != prgate.ExitError {
		t.Fatalf("repo-local --dcredact exit=%d want 2", code4)
	}
}

func TestPRGateE2ECoverageRealGoProfile(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	dcverifyBin := findRealBinForE2E(t, "dcverify")
	if dcverifyBin == "" {
		t.Skip("real dcverify binary not found for coverage E2E test")
	}

	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "go.mod", "module example.com/covdemo\n\ngo 1.22\n")
	writeRepoFile(t, repo, "app.go", "package app\n\nfunc Run(x int) int {\n\treturn 1\n}\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	// Replace line 4 inside Run with lines 4-7 so every added line is executable.
	writeRepoFile(t, repo, "app.go", "package app\n\nfunc Run(x int) int {\n\tif x > 0 {\n\t\treturn x + 1\n\t}\n\treturn 0\n}\n")
	git("add", ".")
	git("commit", "-m", "update Run")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	covDir := t.TempDir()
	logSHA, _, _ := verify.HashTestLogs("PASS", "")
	attPath := writeTestAttestationForPRGate(t, covDir, head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})

	// 1. Omitted --coverage -> coverage.measured=false, status="not measured".
	stdoutNoCov, restoreOut0 := swapStdout(t)
	_, restoreErr0 := swapStderr(t)
	code0 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--test-attestation", attPath,
		"--format", "json",
	})
	restoreErr0()
	restoreOut0()
	if code0 != prgate.ExitPass {
		t.Fatalf("no-coverage exit=%d want 0\nstdout=%s", code0, stdoutNoCov.String())
	}
	var rep0 prgate.Report
	if err := json.Unmarshal(stdoutNoCov.Bytes(), &rep0); err != nil {
		t.Fatal(err)
	}
	if rep0.Coverage.Measured || rep0.Coverage.Status != "not measured" {
		t.Fatalf("expected unmeasured coverage without --coverage, got %+v", rep0.Coverage)
	}

	// 2. Real Go coverprofile (mode: set) covering all added lines (lines 4-7, count=1).
	coveredProf := filepath.Join(covDir, "covered.out")
	coveredContent := "mode: set\n" +
		"example.com/covdemo/app.go:3.21,4.11 1 1\n" +
		"example.com/covdemo/app.go:4.11,6.3 1 1\n" +
		"example.com/covdemo/app.go:7.2,7.10 1 1\n"
	if err := os.WriteFile(coveredProf, []byte(coveredContent), 0o644); err != nil {
		t.Fatal(err)
	}
	mdCovPath := filepath.Join(covDir, "covered.md")
	stdoutCov, restoreOut1 := swapStdout(t)
	stderrCov, restoreErr1 := swapStderr(t)
	code1 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--test-attestation", attPath,
		"--coverage", coveredProf,
		"--format", "json",
		"--markdown-out", mdCovPath,
	})
	restoreErr1()
	restoreOut1()
	if code1 != prgate.ExitPass {
		t.Fatalf("covered profile exit=%d want 0\nstderr=%s\nstdout=%s", code1, stderrCov.String(), stdoutCov.String())
	}
	var rep1 prgate.Report
	if err := json.Unmarshal(stdoutCov.Bytes(), &rep1); err != nil {
		t.Fatal(err)
	}
	if !rep1.Coverage.Measured || rep1.Coverage.Status != "measured" {
		t.Fatalf("expected measured coverage, got %+v", rep1.Coverage)
	}
	if rep1.Summary.AdvisoryFindings != 0 || rep1.Summary.BlockingFindings != 0 {
		t.Fatalf("expected 0 findings on fully covered diff, got findings=%+v", rep1.Findings)
	}
	if !strings.Contains(mustReadFile(t, mdCovPath), "- **Coverage:** measured\n") {
		t.Fatalf("markdown missing measured coverage label:\n%s", mustReadFile(t, mdCovPath))
	}

	// 3. Real Go coverprofile (mode: set) with UNCOVERED added lines (lines 4-7, count=0).
	uncoveredProf := filepath.Join(covDir, "uncovered.out")
	uncoveredContent := "mode: set\n" +
		"example.com/covdemo/app.go:3.21,4.11 1 0\n" +
		"example.com/covdemo/app.go:4.11,6.3 1 0\n" +
		"example.com/covdemo/app.go:7.2,7.10 1 0\n"
	if err := os.WriteFile(uncoveredProf, []byte(uncoveredContent), 0o644); err != nil {
		t.Fatal(err)
	}
	stdoutUncov, restoreOut2 := swapStdout(t)
	stderrUncov, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--test-attestation", attPath,
		"--coverage", uncoveredProf,
		"--format", "json",
	})
	restoreErr2()
	restoreOut2()
	if code2 != prgate.ExitPass {
		t.Fatalf("uncovered profile (advisory) exit=%d want 0\nstderr=%s\nstdout=%s", code2, stderrUncov.String(), stdoutUncov.String())
	}
	var rep2 prgate.Report
	if err := json.Unmarshal(stdoutUncov.Bytes(), &rep2); err != nil {
		t.Fatal(err)
	}
	if !rep2.Coverage.Measured || rep2.Coverage.Status != "measured" {
		t.Fatalf("expected measured coverage on uncovered diff, got %+v", rep2.Coverage)
	}
	foundDiffNotExercised := false
	for _, f := range rep2.Findings {
		if f.GapType == "diff_not_exercised" && !f.Blocking && f.Path == "app.go" {
			foundDiffNotExercised = true
		}
	}
	if !foundDiffNotExercised {
		t.Fatalf("expected advisory diff_not_exercised finding for app.go, got %+v", rep2.Findings)
	}

	// 4. Malformed coverage profile must fail closed (exit 2).
	badProf := filepath.Join(covDir, "bad.out")
	if err := os.WriteFile(badProf, []byte("not-a-coverage-profile\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	stdoutBad, restoreOut3 := swapStdout(t)
	_, restoreErr3 := swapStderr(t)
	code3 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--coverage", badProf,
		"--format", "json",
	})
	restoreErr3()
	restoreOut3()
	if code3 != prgate.ExitError {
		t.Fatalf("malformed coverage profile exit=%d want 2\nstdout=%s", code3, stdoutBad.String())
	}
}

func TestPRGateE2EAccessProvenanceAndOlderBinaryFallback(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nvar count int\nfunc Run() { count++ }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nvar count int\nfunc Run() { count += 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	// The fakes' blast names app_test.go; since #286 enforce mode passes only
	// with a passing attestation for every affected test.
	logSHA, _, _ := verify.HashTestLogs("PASS", "")
	attPath := writeTestAttestationForPRGate(t, t.TempDir(), head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})

	// 1. Older devmap binary without `access` subcommand: exit 0 + unavailable notice.
	oldDevmap := makeFakeDevmapForPRGate(t, base, head)
	stdoutOld, restoreOutOld := swapStdout(t)
	stderrOld, restoreErrOld := swapStderr(t)
	codeOld := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--mode", "enforce",
		"--devmap", oldDevmap,
		"--dcverify", dcverifyBin,
		"--test-attestation", attPath,
		"--format", "json",
	})
	restoreErrOld()
	restoreOutOld()
	if codeOld != prgate.ExitPass {
		t.Fatalf("older devmap exit=%d want 0\nstderr=%s\nstdout=%s", codeOld, stderrOld.String(), stdoutOld.String())
	}
	var repOld prgate.Report
	if err := json.Unmarshal(stdoutOld.Bytes(), &repOld); err != nil {
		t.Fatalf("older devmap stdout json: %v", err)
	}
	foundUnavail := false
	for _, n := range repOld.Notices {
		if n.Code == prgate.AccessNoticeUnavailable {
			foundUnavail = true
		}
	}
	if !foundUnavail {
		t.Fatalf("older devmap report missing %s notice: %+v", prgate.AccessNoticeUnavailable, repOld.Notices)
	}

	// 2. Newer devmap binary supporting `access`: exit 0 + mutating & unrecorded notices + summary counts.
	binDir := t.TempDir()
	newDevmap := filepath.Join(binDir, "devmap")
	blastJSON := `{"change":"` + base + `..` + head + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]}`
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest) echo "Usage: devmap manifest --graph-output PATH"; exit 0 ;;
  build) echo '{"nodes":2,"edges":1}'; exit 0 ;;
  status) echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'; exit 0 ;;
  blast) printf '%s\n' '` + blastJSON + `'; exit 0 ;;
` + prGateFakeDevmapAnalysisCases(base, head) + prGateFakeDevmapRangeCases(base, head) + `  access)
    if [ "$2" = "--help" ]; then echo "Usage: devmap access <SYMBOL>"; exit 0; fi
    printf '{"symbol":"app.go::Run","writes":[{"file_path":"app.go","line":3}],"reads":[],"truncated":false,"unrecorded_sites":2}\n'
    exit 0
    ;;
  *) echo "unexpected devmap args: $*" >&2; exit 1 ;;
esac
`
	if err := os.WriteFile(newDevmap, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	stdoutNew, restoreOutNew := swapStdout(t)
	stderrNew, restoreErrNew := swapStderr(t)
	codeNew := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--mode", "enforce",
		"--devmap", newDevmap,
		"--dcverify", dcverifyBin,
		"--test-attestation", attPath,
		"--format", "json",
	})
	restoreErrNew()
	restoreOutNew()
	if codeNew != prgate.ExitPass {
		t.Fatalf("access-capable devmap exit=%d want 0\nstderr=%s\nstdout=%s", codeNew, stderrNew.String(), stdoutNew.String())
	}
	var repNew prgate.Report
	if err := json.Unmarshal(stdoutNew.Bytes(), &repNew); err != nil {
		t.Fatalf("new devmap stdout json: %v", err)
	}
	if repNew.Summary.MutatingSeeds != 1 || repNew.Summary.UnrecordedSites != 2 {
		t.Fatalf("unexpected access summary counts: %+v", repNew.Summary)
	}
	codes := map[string]bool{}
	for _, n := range repNew.Notices {
		codes[n.Code] = true
	}
	if !codes[prgate.AccessNoticeMutatingSeeds] || !codes[prgate.AccessNoticeUnrecordedSites] {
		t.Fatalf("expected mutating and unrecorded notices, got %+v", repNew.Notices)
	}
}

func TestPRGateE2EIncompleteBlastFailClosedAndWaiver(t *testing.T) {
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

	binDir := t.TempDir()
	devmapBin := filepath.Join(binDir, "devmap")
	incompleteBlastJSON := `{"change":"` + base + `..` + head + `","complete":false,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[],"impacted":[],"tests":[],"unattributed":[{"path":"app.go","reason":{"kind":"outside_every_symbol"}}],"unavailable":[{"kind":"impact_incomplete","depth":3,"reached":100},{"kind":"change_unattributed"}]}`
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output PATH"
    exit 0
    ;;
  build)
    echo '{"nodes":2,"edges":1}'
    exit 0
    ;;
  status)
    echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  blast)
    printf '%s\n' '` + incompleteBlastJSON + `'
    exit 0
    ;;
` + prGateFakeDevmapAnalysisCases(base, head) + prGateFakeDevmapRangeCases(base, head) + `  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
	if err := os.WriteFile(devmapBin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)

	// 1. Default policy fails closed with exit 2.
	stdout1, restoreOut1 := swapStdout(t)
	_, restoreErr1 := swapStderr(t)
	code1 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr1()
	restoreOut1()
	if code1 != prgate.ExitError {
		t.Fatalf("default incomplete blast exit=%d want 2\nstdout=%s", code1, stdout1.String())
	}
	var rep1 prgate.Report
	if err := json.Unmarshal(stdout1.Bytes(), &rep1); err != nil {
		t.Fatalf("unmarshal default report: %v", err)
	}
	if rep1.Outcome != prgate.OutcomeError || rep1.StatusState != "error" || rep1.AllowIncompleteBlast || len(rep1.Degraded) != 2 {
		t.Fatalf("unexpected default incomplete blast report: %+v", rep1)
	}

	// 2. Trusted --allow-incomplete-blast downgrades completeness gaps to notices and exits 0.
	outDir := t.TempDir()
	mdPath := filepath.Join(outDir, "pr-gate.md")
	sarifPath := filepath.Join(outDir, "pr-gate.sarif")
	stdout2, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--allow-incomplete-blast",
		"--format", "json",
		"--markdown-out", mdPath,
		"--sarif-out", sarifPath,
	})
	restoreErr2()
	restoreOut2()
	if code2 != prgate.ExitPass {
		t.Fatalf("waived incomplete blast exit=%d want 0\nstdout=%s", code2, stdout2.String())
	}
	var rep2 prgate.Report
	if err := json.Unmarshal(stdout2.Bytes(), &rep2); err != nil {
		t.Fatalf("unmarshal waived report: %v", err)
	}
	// The two waived blast completeness gaps become notices. The fake devmap
	// also lacks access-provenance and structural queries, so the branch's
	// advisory access_provenance_unavailable / structural_diagnostics_degraded
	// notices are present too; count only the blast ones here.
	waivedBlastNotices := 0
	for _, n := range rep2.Notices {
		if n.Code == prgate.BlastNoticeImpactIncomplete || n.Code == prgate.BlastNoticeOutsideEverySymbol {
			waivedBlastNotices++
		}
	}
	if rep2.Outcome != prgate.OutcomeSuccess || rep2.StatusState != "success" || !rep2.AllowIncompleteBlast || len(rep2.Degraded) != 0 || waivedBlastNotices != 2 {
		t.Fatalf("unexpected waived incomplete blast report: %+v", rep2)
	}
	md := mustReadFile(t, mdPath)
	if !strings.Contains(md, "| Blast complete | no |") || !strings.Contains(md, "| Notices | "+strconv.Itoa(len(rep2.Notices))+" |") || !strings.Contains(md, "--allow-incomplete-blast") {
		t.Fatalf("waived markdown missing expected completeness/notice fields:\n%s", md)
	}
	sarif := mustReadFile(t, sarifPath)
	if !strings.Contains(sarif, `"ruleId": "notice/blast_impact_incomplete"`) || !strings.Contains(sarif, `"level": "note"`) {
		t.Fatalf("waived sarif missing note-level notice results:\n%s", sarif)
	}
}

func mustReadFile(t *testing.T, path string) string {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return string(b)
}

func makeFakeBinDirForPRGateAction(t *testing.T, baseSHA, headSHA, dcverifyReply string) string {
	t.Helper()
	binDir := t.TempDir()
	dmSrc := makeFakeDevmapForPRGate(t, baseSHA, headSHA)
	dcvSrc := makeFakeDCVerifyForPRGate(t, dcverifyReply)
	for _, pair := range [][2]string{
		{dmSrc, filepath.Join(binDir, "devmap")},
		{dcvSrc, filepath.Join(binDir, "dcverify")},
	} {
		data, err := os.ReadFile(pair[0])
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(pair[1], data, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	return binDir
}

// TestPRGateE2EActionSubcommandWithoutAttestationFailsClosed pins that
// `pr-gate action` keeps #286's fail-closed default: a clean run whose blast
// names an affected test, with no --test-attestation, ends attestation_missing
// (exit 2) exactly as plain pr-gate does.
func TestPRGateE2EActionSubcommandWithoutAttestationFailsClosed(t *testing.T) {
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

	// The fake blast names app_test.go as an affected test.
	binDir := makeFakeBinDirForPRGateAction(t, base, head, e2eCleanDCVerify)
	outDir := t.TempDir()
	ghOutput := filepath.Join(t.TempDir(), "github_output.txt")
	t.Setenv("GITHUB_OUTPUT", ghOutput)
	t.Setenv("GITHUB_STEP_SUMMARY", "")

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
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitError {
		t.Fatalf("action without attestation exit=%d want 2\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal([]byte(mustReadFile(t, filepath.Join(outDir, "pr-gate.json"))), &rep); err != nil {
		t.Fatalf("unmarshal report: %v", err)
	}
	if rep.Outcome != prgate.OutcomeError || rep.ErrorCode != "attestation_missing" {
		t.Fatalf("outcome=%q error_code=%q want error/attestation_missing: %+v", rep.Outcome, rep.ErrorCode, rep)
	}
	if rep.TestAttestation.Provided || rep.Summary.AffectedTestsMissing != 1 {
		t.Fatalf("unexpected attestation summary: %+v / %+v", rep.TestAttestation, rep.Summary)
	}
	if !strings.Contains(mustReadFile(t, ghOutput), "exit_code=2\n") {
		t.Fatalf("expected exit_code=2 in GITHUB_OUTPUT:\n%s", mustReadFile(t, ghOutput))
	}
}

func TestPRGateE2EActionSubcommand(t *testing.T) {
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
	// Precondition, not a behaviour change: the fake blast names app_test.go,
	// and since #286 an enforce-mode run with affected tests passes only with a
	// passing attestation bound to the head commit. The success runs below
	// supply one through `pr-gate action --test-attestation`, the same option
	// and code path as plain pr-gate (see a56fc0b0 for the same fix there).
	logSHA, _, _ := verify.HashTestLogs("PASS", "")
	attPath := writeTestAttestationForPRGate(t, t.TempDir(), head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})

	var oidcHits, relayHits, statusPosts, commentPosts int
	oidcSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		oidcHits++
		_ = json.NewEncoder(w).Encode(map[string]string{"value": "oidc-jwt"})
	}))
	defer oidcSrv.Close()

	relaySrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		relayHits++
		_ = json.NewEncoder(w).Encode(map[string]any{"allowed": true})
	}))
	defer relaySrv.Close()

	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/statuses/"+head:
			statusPosts++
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

	// 1. Same-repo private PR: OIDC auth + env unset + outputs + summary + GitHub status & comment.
	t.Setenv("DEVMAP_BIN", "/nonexistent/evil-devmap")
	t.Setenv("MANVI_VERIFY_BINARY", "/nonexistent/evil-dcverify")
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	t.Setenv("ACTIONS_ID_TOKEN_REQUEST_URL", oidcSrv.URL)
	t.Setenv("ACTIONS_ID_TOKEN_REQUEST_TOKEN", "oidc-req-secret")
	t.Setenv("GITHUB_TOKEN", "ghs_test_token")

	outDir := t.TempDir()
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
		"--relay-url", relaySrv.URL,
		"--repo-visibility", "private",
		"--github-repository", "octo/repo",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "100",
		"--pr-number", "17",
		"--github-api-base", ghSrv.URL,
	})
	restoreErr()
	restoreOut()

	if code != 0 {
		t.Fatalf("action same-repo exit=%d want 0\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	if oidcHits != 1 || relayHits != 1 || statusPosts != 1 || commentPosts != 1 {
		t.Fatalf("hits: oidc=%d relay=%d status=%d comment=%d", oidcHits, relayHits, statusPosts, commentPosts)
	}
	if os.Getenv("DEVMAP_BIN") != "" || os.Getenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY") != "" {
		t.Fatalf("override env vars were not unset")
	}
	outText := mustReadFile(t, ghOutput)
	for _, want := range []string{"outcome=success\n", "exit_code=0\n", "should_post=true\n", "status_state=success\n", "has_sarif=true\n"} {
		if !strings.Contains(outText, want) {
			t.Fatalf("GITHUB_OUTPUT missing %q:\n%s", want, outText)
		}
	}
	summaryText := mustReadFile(t, ghSummary)
	if !strings.HasPrefix(summaryText, prgate.StickyMarker+"\n") {
		t.Fatalf("GITHUB_STEP_SUMMARY missing sticky marker:\n%s", summaryText)
	}

	// 2. Fork PR + public repo: bypasses OIDC relay AND skips GitHub writes, still writes summary.
	forkSummary := filepath.Join(t.TempDir(), "fork_summary.md")
	forkOutput := filepath.Join(t.TempDir(), "fork_output.txt")
	t.Setenv("GITHUB_OUTPUT", forkOutput)
	t.Setenv("GITHUB_STEP_SUMMARY", forkSummary)
	stdout2, restoreOut2 := swapStdout(t)
	stderr2, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", binDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--test-attestation", attPath,
		"--relay-url", relaySrv.URL,
		"--repo-visibility", "public",
		"--github-repository", "octo/repo",
		"--github-repo-id", "100",
		"--pr-head-repo-id", "999",
		"--pr-number", "17",
		"--github-api-base", ghSrv.URL,
	})
	restoreErr2()
	restoreOut2()

	if code2 != 0 {
		t.Fatalf("action fork exit=%d want 0\nstderr=%s", code2, stderr2.String())
	}
	if oidcHits != 1 || relayHits != 1 || statusPosts != 1 || commentPosts != 1 {
		t.Fatalf("fork/public run must not call relay or GitHub writes: oidc=%d relay=%d status=%d comment=%d", oidcHits, relayHits, statusPosts, commentPosts)
	}
	if !strings.Contains(stdout2.String(), "public repository detected") || !strings.Contains(stdout2.String(), "fork pull request detected") {
		t.Fatalf("expected public bypass and fork notice in stdout:\n%s", stdout2.String())
	}
	if !strings.HasPrefix(mustReadFile(t, forkSummary), prgate.StickyMarker+"\n") {
		t.Fatalf("fork PR must still write GITHUB_STEP_SUMMARY")
	}

	// 3. Symlink binary escaping into GITHUB_WORKSPACE must be rejected (exit 2).
	evilBinDir := t.TempDir()
	wsTarget := filepath.Join(repo, "evil-devmap")
	if err := os.WriteFile(wsTarget, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(wsTarget, filepath.Join(evilBinDir, "devmap")); err == nil {
		dcvBytes, _ := os.ReadFile(filepath.Join(binDir, "dcverify"))
		_ = os.WriteFile(filepath.Join(evilBinDir, "dcverify"), dcvBytes, 0o755)
		_, restoreOut3 := swapStdout(t)
		_, restoreErr3 := swapStderr(t)
		code3 := dispatch([]string{
			"pr-gate", "action",
			"--mode", "enforce",
			"--repo", repo,
			"--workspace", repo,
			"--bin-dir", evilBinDir,
			"--base", base,
			"--head", head,
		})
		restoreErr3()
		restoreOut3()
		if code3 != prgate.ExitError {
			t.Fatalf("symlink-into-workspace binary exit=%d want 2", code3)
		}
	}

	// 4. --defer-exit-code on blocking findings writes exit_code=1 to GITHUB_OUTPUT and returns 0.
	failBinDir := makeFakeBinDirForPRGateAction(t, base, head, e2eSecretDCVerify)
	deferOut := filepath.Join(t.TempDir(), "defer_output.txt")
	t.Setenv("GITHUB_OUTPUT", deferOut)
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	_, restoreOut4 := swapStdout(t)
	_, restoreErr4 := swapStderr(t)
	code4 := dispatch([]string{
		"pr-gate", "action",
		"--defer-exit-code",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", failBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr4()
	restoreOut4()
	if code4 != 0 {
		t.Fatalf("--defer-exit-code exit=%d want 0", code4)
	}
	if !strings.Contains(mustReadFile(t, deferOut), "exit_code=1\n") {
		t.Fatalf("expected exit_code=1 in GITHUB_OUTPUT:\n%s", mustReadFile(t, deferOut))
	}
}

func TestPRGateE2EResolvePRAndPostSubcommands(t *testing.T) {
	headSHA := strings.Repeat("a", 40)
	baseSHA := strings.Repeat("b", 40)

	var statusStates []string
	var commentBodies []string

	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		switch {
		case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/pulls/88":
			_ = json.NewEncoder(w).Encode(map[string]any{
				"number": 88,
				"state":  "open",
				"head":   map[string]any{"sha": headSHA, "repo": map[string]any{"id": 500}},
				"base":   map[string]any{"sha": baseSHA, "repo": map[string]any{"id": 100}},
			})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/statuses/"+headSHA:
			var body struct {
				State string `json:"state"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			statusStates = append(statusStates, body.State)
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":1}`))
		case r.Method == http.MethodGet && r.URL.Path == "/repos/octo/repo/issues/88/comments":
			_ = json.NewEncoder(w).Encode([]any{})
		case r.Method == http.MethodPost && r.URL.Path == "/repos/octo/repo/issues/88/comments":
			var body struct {
				Body string `json:"body"`
			}
			_ = json.NewDecoder(r.Body).Decode(&body)
			commentBodies = append(commentBodies, body.Body)
			w.WriteHeader(http.StatusCreated)
			_, _ = w.Write([]byte(`{"id":2}`))
		default:
			t.Fatalf("unexpected GitHub request: %s %s", r.Method, r.URL.String())
		}
	}))
	defer ghSrv.Close()

	t.Setenv("GITHUB_TOKEN", "ghs_test")
	artDir := t.TempDir()
	metaPath := filepath.Join(artDir, "pr-gate-meta.json")
	ghOutput := filepath.Join(t.TempDir(), "resolve_output.txt")
	wrPRs := `[{"number":88,"head":{"sha":"` + headSHA + `","repo":{"id":500}},"base":{"repo":{"id":100}}}]`

	// 1. resolve-pr writes pr-gate-meta.json and GITHUB_OUTPUT.
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate", "resolve-pr",
		"--github-repository", "octo/repo",
		"--base-repo-id", "100",
		"--head-sha", headSHA,
		"--head-repo-id", "500",
		"--workflow-run-prs-json", wrPRs,
		"--meta-out", metaPath,
		"--github-output", ghOutput,
		"--github-api-base", ghSrv.URL,
	})
	restoreErr()
	restoreOut()
	if code != 0 {
		t.Fatalf("resolve-pr exit=%d want 0\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	if !strings.Contains(mustReadFile(t, ghOutput), "pr_number=88\n") {
		t.Fatalf("resolve-pr GITHUB_OUTPUT missing pr_number=88:\n%s", mustReadFile(t, ghOutput))
	}

	// Write matching pr-gate.json and pr-gate.md artifacts.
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
	if err := os.WriteFile(filepath.Join(artDir, "pr-gate.md"), []byte(prgate.StickyMarker+"\n### Passed\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// 2. post validates artifacts and publishes commit status + sticky comment.
	_, restoreOut2 := swapStdout(t)
	stderr2, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate", "post",
		"--artifacts-dir", artDir,
		"--github-repository", "octo/repo",
		"--base-repo-id", "100",
		"--workflow-run-head-sha", headSHA,
		"--workflow-run-head-repo-id", "500",
		"--analysis-result", "success",
		"--github-api-base", ghSrv.URL,
	})
	restoreErr2()
	restoreOut2()
	if code2 != 0 {
		t.Fatalf("post happy path exit=%d want 0\nstderr=%s", code2, stderr2.String())
	}
	if len(statusStates) != 1 || statusStates[0] != "success" || len(commentBodies) != 1 {
		t.Fatalf("statusStates=%v commentBodies=%d", statusStates, len(commentBodies))
	}

	// 3. post fails closed with an error status when an artifact is missing.
	_ = os.Remove(filepath.Join(artDir, "pr-gate.json"))
	_, restoreOut3 := swapStdout(t)
	_, restoreErr3 := swapStderr(t)
	code3 := dispatch([]string{
		"pr-gate", "post",
		"--artifacts-dir", artDir,
		"--github-repository", "octo/repo",
		"--base-repo-id", "100",
		"--workflow-run-head-sha", headSHA,
		"--workflow-run-head-repo-id", "500",
		"--analysis-result", "failure",
		"--github-api-base", ghSrv.URL,
	})
	restoreErr3()
	restoreOut3()
	if code3 != prgate.ExitError {
		t.Fatalf("post fail-closed exit=%d want 2", code3)
	}
	if len(statusStates) != 2 || statusStates[1] != "error" {
		t.Fatalf("expected fail-closed error status, got %v", statusStates)
	}
}

func makeCustomFakeDevmapForPRGate(t *testing.T, baseSHA, headSHA, previewBody, shapeCheckBody string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	binDir := t.TempDir()
	bin := filepath.Join(binDir, "devmap")
	blastJSON := `{"change":"` + baseSHA + `..` + headSHA + `","complete":true,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[{"distance":1,"path":"app_test.go"}],"unattributed":[],"unavailable":[]}`
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output PATH"
    exit 0
    ;;
  build)
    echo '{"nodes":2,"edges":1}'
    exit 0
    ;;
  status)
    echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  blast)
    printf '%s\n' '` + blastJSON + `'
    exit 0
    ;;
` + prGateFakeDevmapRangeCases(baseSHA, headSHA) + `  preview)
    ` + previewBody + `
    ;;
  shape-check)
    ` + shapeCheckBody + `
    ;;
  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func TestPRGateE2EBreakingChangesAndDegradedPreview(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc RemovedFn() {}\nfunc Run(a int) int { return a }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run(a int, b int) int { return a + b }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)

	// 1. Removed symbol (reported as Added when preview compares head-on-disk vs base-on-stdin),
	//    changed signature with active callers, and API shape mismatch -> exit 1 with all 3 blocking findings.
	breakingDevmap := makeCustomFakeDevmapForPRGate(t, base, head,
		`cat >/dev/null
printf '%s\n' '{"file_path":"app.go","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[{"symbol_name":"RemovedFn","qualified_name":"app.go::RemovedFn","kind":"function","change":"Added"},{"symbol_name":"Run","qualified_name":"app.go::Run","kind":"function","change":"SignatureChanged"}],"broken_callers":{"items":[{"target_symbol":"app.go::Run","caller_file":"caller.go","caller_symbol":"caller.go::Main","confidence":0.95}],"shown":1,"hidden":0,"total":1,"truncated":false}}'
exit 0`,
		`printf '%s\n' '{"checks":[{"route":"/api/items","verb":"GET","route_id":"GET /api/items","missing_in_handler":["price"],"mismatch":true,"verdict":"mismatch","consumer_count":1}],"mismatch_count":1,"mismatches":[{"route":"/api/items","verb":"GET","route_id":"GET /api/items","missing_in_handler":["price"],"mismatch":true,"verdict":"mismatch","consumer_count":1}],"scan":{"complete":true}}'
exit 0`,
	)

	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", breakingDevmap,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitFail {
		t.Fatalf("breaking changes exit=%d want 1\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	var rep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
		t.Fatalf("unmarshal json: %v\n%s", err, stdout.String())
	}
	if rep.Summary.BlockingFindings != 3 {
		t.Fatalf("blocking_findings=%d want 3: %+v", rep.Summary.BlockingFindings, rep.Findings)
	}
	gotGapTypes := map[string]bool{}
	for _, f := range rep.Findings {
		gotGapTypes[f.GapType] = true
	}
	for _, want := range []string{"breaking_symbol_removed", "breaking_signature_changed", "api_shape_mismatch"} {
		if !gotGapTypes[want] {
			t.Errorf("missing expected gap_type %q in %+v", want, rep.Findings)
		}
	}

	// 2. Preview parse failure -> degraded exit 2.
	parseFailDevmap := makeCustomFakeDevmapForPRGate(t, base, head,
		`cat >/dev/null
printf '%s\n' '{"file_path":"app.go","parse_status":"Failed","delta_available":false,"file_is_indexed":true,"compared_against":"disk","symbols":[],"broken_callers":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false}}'
exit 0`,
		`printf '%s\n' '{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}'
exit 0`,
	)
	stdout2, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", parseFailDevmap,
		"--dcverify", dcverifyBin,
		"--format", "json",
	})
	restoreErr2()
	restoreOut2()
	if code2 != prgate.ExitError {
		t.Fatalf("preview parse failure exit=%d want 2\nstdout=%s", code2, stdout2.String())
	}

	// 3. Preview timeout -> degraded exit 2.
	timeoutDevmap := makeCustomFakeDevmapForPRGate(t, base, head,
		`sleep 5; exit 0`,
		`printf '%s\n' '{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}'
exit 0`,
	)
	stdout3, restoreOut3 := swapStdout(t)
	_, restoreErr3 := swapStderr(t)
	code3 := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", timeoutDevmap,
		"--dcverify", dcverifyBin,
		"--timeout", "400ms",
		"--format", "json",
	})
	restoreErr3()
	restoreOut3()
	if code3 != prgate.ExitError {
		t.Fatalf("preview timeout exit=%d want 2\nstdout=%s", code3, stdout3.String())
	}
}

func TestPRGateE2ETestAttestationFlag(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	logSHA, _, _ := verify.HashTestLogs("output", "")

	run := func(extraArgs ...string) (int, prgate.Report) {
		t.Helper()
		args := []string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--mode", "enforce",
			"--devmap", devmapBin,
			"--dcverify", dcverifyBin,
			"--format", "json",
		}
		args = append(args, extraArgs...)
		stdout, restoreOut := swapStdout(t)
		_, restoreErr := swapStderr(t)
		code := dispatch(args)
		restoreErr()
		restoreOut()
		var rep prgate.Report
		if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
			t.Fatalf("json unmarshal (exit=%d): %v\n%s", code, err, stdout.String())
		}
		return code, rep
	}

	// 1. Missing --test-attestation when AffectedTests is non-empty -> exit 2.
	if code, rep := run(); code != prgate.ExitError || rep.ErrorCode != "attestation_missing" {
		t.Fatalf("missing attestation: exit=%d rep=%+v", code, rep)
	}

	// 2. Stale attestation bound to base instead of head -> exit 2.
	stalePath := writeTestAttestationForPRGate(t, t.TempDir(), base, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})
	if code, rep := run("--test-attestation", stalePath); code != prgate.ExitError || rep.ErrorCode != "attestation_head_mismatch" {
		t.Fatalf("stale attestation: exit=%d rep=%+v", code, rep)
	}

	// 3. Malformed attestation file -> exit 2.
	badPath := filepath.Join(t.TempDir(), "bad.json")
	if err := os.WriteFile(badPath, []byte(`{not valid json`), 0o600); err != nil {
		t.Fatal(err)
	}
	if code, rep := run("--test-attestation", badPath); code != prgate.ExitError || rep.ErrorCode != "attestation_invalid" {
		t.Fatalf("malformed attestation: exit=%d rep=%+v", code, rep)
	}

	// 4. Failing affected test -> exit 1 (OutcomeFailure).
	failPath := writeTestAttestationForPRGate(t, t.TempDir(), head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetFailed, ExitCode: 1, LogSHA256: logSHA},
	})
	if code, rep := run("--test-attestation", failPath); code != prgate.ExitFail || rep.Outcome != prgate.OutcomeFailure {
		t.Fatalf("failing attestation: exit=%d rep=%+v", code, rep)
	}
}

func TestPRGateE2EBlastDetailFlag(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	devmapBin := makeFakeDevmapForPRGate(t, base, head)
	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
	outDir := t.TempDir()
	mdSymbolsPath := filepath.Join(outDir, "pr-gate-symbols.md")
	// Since #286 an enforce run whose blast names affected tests needs a
	// passing attestation bound to head.
	logSHA, _, _ := verify.HashTestLogs("output", "")
	attPath := writeTestAttestationForPRGate(t, t.TempDir(), head, []verify.TestTargetAttestation{
		{Target: "app_test.go", Status: verify.TestTargetPassed, ExitCode: 0, LogSHA256: logSHA},
	})

	// 1. --blast-detail=symbols includes escaped seed symbols in Markdown.
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--blast-detail", "symbols",
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
		"--markdown-out", mdSymbolsPath,
		"--test-attestation", attPath,
	})
	restoreErr()
	restoreOut()
	if code != prgate.ExitPass {
		t.Fatalf("symbols mode exit=%d want 0\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	md := mustReadFile(t, mdSymbolsPath)
	if !strings.Contains(md, "##### Changed Seed Symbols") || !strings.Contains(md, "`app.go\\x3a\\x3aRun`") {
		t.Fatalf("symbols mode markdown missing seed symbol:\n%s", md)
	}

	// 2. Invalid --blast-detail returns ExitUsage (64).
	_, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	badCode := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--blast-detail", "bogus",
	})
	restoreErr2()
	restoreOut2()
	if badCode != prgate.ExitUsage {
		t.Fatalf("invalid --blast-detail exit=%d want %d", badCode, prgate.ExitUsage)
	}
}

func makeFakeDevmapForFile(t *testing.T, baseSHA, headSHA, changedFile string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	binDir := t.TempDir()
	bin := filepath.Join(binDir, "devmap")
	blastJSON := `{"change":"` + baseSHA + `..` + headSHA + `","complete":true,"changed_files":[{"path":"` + changedFile + `","status":{"kind":"modified"}}],"seeds":[{"file_path":"` + changedFile + `","qualified_name":"` + changedFile + `::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}`
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output PATH"
    exit 0
    ;;
  build)
    echo '{"nodes":2,"edges":1}'
    exit 0
    ;;
  status)
    echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  blast)
    printf '%s\n' '` + blastJSON + `'
    exit 0
    ;;
  preview)
    cat >/dev/null
    echo '{"file_path":"` + changedFile + `","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[],"broken_callers":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false}}'
    exit 0
    ;;
  shape-check)
    echo '{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}'
    exit 0
    ;;
` + prGateFakeDevmapBreakingCase(baseSHA, headSHA) + prGateFakeDevmapRangeCases(baseSHA, headSHA) + `  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func TestPRGateE2EIncrementalRangeDiffAndFallback(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "a.go", "package app\nfunc A() int { return 1 }\n")
	writeRepoFile(t, repo, "b.go", "package app\nfunc B() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	git("checkout", "-b", "feature")
	writeRepoFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go")
	reviewed := git("rev-parse", "HEAD")

	// commit 2 carries enough unchanged context that git range-diff pairs
	// its rewrite below as `!` rather than as a dropped `<` plus added `>`.
	const bTail = "func C() int { return 3 }\nfunc D() int { return 4 }\nfunc E() int { return 5 }\nfunc F() int { return 6 }\n"
	writeRepoFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	head := git("rev-parse", "HEAD")

	dcverifyB := makeFakeDCVerifyForPRGate(t, `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["b.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":["b.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"b.go","added_lines":1,"substantive_lines":1}]}}`)

	// 1. Fast-forward incremental path: only b.go is analyzed.
	devmapInc := makeFakeDevmapForFile(t, reviewed, head, "b.go")
	stdout, restoreOut := swapStdout(t)
	stderr, restoreErr := swapStderr(t)
	code := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--last-reviewed-sha", reviewed,
		"--last-merge-base-sha", base,
		"--devmap", devmapInc,
		"--dcverify", dcverifyB,
		"--format", "json",
	})
	restoreErr()
	restoreOut()
	if code != prgate.ExitPass {
		t.Fatalf("incremental exit=%d want 0\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
	}
	var incRep prgate.Report
	if err := json.Unmarshal(stdout.Bytes(), &incRep); err != nil {
		t.Fatalf("decode incremental report: %v", err)
	}
	if incRep.AnalysisMode != prgate.AnalysisModeIncremental || incRep.DiffBaseSHA != reviewed || incRep.Summary.ChangedFiles != 1 {
		t.Fatalf("unexpected incremental report: %+v", incRep)
	}

	// 2. Force-push range-diff path: commit 1 unchanged (=), commit 2 rewritten (!).
	git("checkout", "-b", "feature-rewritten", base)
	writeRepoFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "commit 1: update a.go")
	rewrittenC1 := git("rev-parse", "HEAD")
	writeRepoFile(t, repo, "b.go", "package app\nfunc B() int { return 9 }\n"+bTail)
	git("add", ".")
	git("commit", "-m", "commit 2: update b.go")
	rewrittenHead := git("rev-parse", "HEAD")

	devmapRD := makeFakeDevmapForFile(t, rewrittenC1, rewrittenHead, "b.go")
	stdoutRD, restoreOutRD := swapStdout(t)
	stderrRD, restoreErrRD := swapStderr(t)
	codeRD := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", rewrittenHead,
		"--last-reviewed-sha", head,
		"--last-merge-base-sha", base,
		"--devmap", devmapRD,
		"--dcverify", dcverifyB,
		"--format", "json",
	})
	restoreErrRD()
	restoreOutRD()
	if codeRD != prgate.ExitPass {
		t.Fatalf("range-diff exit=%d want 0\nstderr=%s\nstdout=%s", codeRD, stderrRD.String(), stdoutRD.String())
	}
	var rdRep prgate.Report
	if err := json.Unmarshal(stdoutRD.Bytes(), &rdRep); err != nil {
		t.Fatalf("decode range-diff report: %v", err)
	}
	if rdRep.AnalysisMode != prgate.AnalysisModeRangeDiff || rdRep.DiffBaseSHA != rewrittenC1 || rdRep.Summary.ChangedFiles != 1 {
		t.Fatalf("unexpected range-diff report: %+v", rdRep)
	}

	// 3. Unreachable --last-reviewed-sha falls back safely to full merge_base..head_sha.
	git("checkout", "feature")
	missingSHA := strings.Repeat("f", 40)
	// Full diff touches both a.go and b.go; verify fallback metadata and diff_base_sha == base.
	stdoutFB, restoreOutFB := swapStdout(t)
	_, restoreErrFB := swapStderr(t)
	_ = dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--last-reviewed-sha", missingSHA,
		"--devmap", devmapInc,
		"--dcverify", dcverifyB,
		"--format", "json",
	})
	restoreErrFB()
	restoreOutFB()
	var fbRep prgate.Report
	if err := json.Unmarshal(stdoutFB.Bytes(), &fbRep); err != nil {
		t.Fatalf("decode fallback report: %v", err)
	}
	if fbRep.AnalysisMode != prgate.AnalysisModeFullFallback || fbRep.FallbackReason != prgate.FallbackLastReviewedUnreachable || fbRep.DiffBaseSHA != base || fbRep.Summary.ChangedFiles != 2 {
		t.Fatalf("unexpected fallback report: %+v", fbRep)
	}

	// 4. Invalid --last-reviewed-sha exits with usage error (64).
	_, restoreOutBad := swapStdout(t)
	_, restoreErrBad := swapStderr(t)
	codeBad := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--last-reviewed-sha", "--not-a-sha",
	})
	restoreErrBad()
	restoreOutBad()
	if codeBad != prgate.ExitUsage {
		t.Fatalf("invalid --last-reviewed-sha exit=%d want %d", codeBad, prgate.ExitUsage)
	}
}

// makeFakeDevmapForMergeBaseScope is makeFakeDevmapForFile for an incremental
// run whose blast, diff-check, preview and shape-check cover
// lastReviewed..head while breaking-check and diagnostics must cover
// mergeBase..head. Its breaking-check arm fails unless it is asked for exactly
// --base=<mergeBase> --head=<head>. Its diagnostics arm reports
// unwiredFile as unwired, the way a real devmap does, only when that file is
// among the --path arguments it was given.
func makeFakeDevmapForMergeBaseScope(t *testing.T, mergeBase, lastReviewed, head, changedFile, unwiredFile string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	binDir := t.TempDir()
	bin := filepath.Join(binDir, "devmap")
	blastJSON := `{"change":"` + lastReviewed + `..` + head + `","complete":true,"changed_files":[{"path":"` + changedFile + `","status":{"kind":"modified"}}],"seeds":[{"file_path":"` + changedFile + `","qualified_name":"` + changedFile + `::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[]}`
	breakingJSON := `{"schema":"dc.breaking_check/v1","base_sha":"` + mergeBase + `","head_sha":"` + head + `","generation_id":1,"verdict":"pass","blocking_count":0,"advisory_count":0,"broken_callers_count":0,"transitive_broken_callers_count":0,"updated_callers_count":0,"route_mismatches_count":0,"api_impact_high_risk_count":0,"findings":[],"files":[],"route_contracts":[],"degraded":[],"cache_stats":{"range_cache_hit":false,"file_cache_hits":0,"file_cache_misses":2,"files_evaluated":1,"files_skipped_unchanged":0,"extractor_mode":"treesitter"}}`
	diagUnwired := `{"schema_version":1,"generation_id":1,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":["` + unwiredFile + `"],"total":1},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
	diagClean := strings.Replace(diagUnwired, `{"paths":["`+unwiredFile+`"],"total":1}`, `{"paths":[],"total":0}`, 1)
	diffCheckJSON := `{"change":"%s..%s","base_sha":"%s","head_sha":"%s","complete":true,"cancelled":false,"files_total":1,"files_checked":1,"files_skipped_non_source":0,"findings":[],"degraded":[]}`
	script := `#!/bin/sh
if [ "$1" = "--json" ]; then
  shift
fi
case "$1" in
  manifest)
    echo "Usage: devmap manifest --graph-output PATH"
    exit 0
    ;;
  build)
    echo '{"nodes":2,"edges":1}'
    exit 0
    ;;
  status)
    echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  blast)
    printf '%s\n' '` + blastJSON + `'
    exit 0
    ;;
  preview)
    cat >/dev/null
    echo '{"file_path":"` + changedFile + `","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[],"broken_callers":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false}}'
    exit 0
    ;;
  shape-check)
    echo '{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}'
    exit 0
    ;;
  breaking-check)
    if [ "$2" != "--base=` + mergeBase + `" ] || [ "$3" != "--head=` + head + `" ]; then
      echo "breaking-check asked for $2 $3, want the merge-base range" >&2
      exit 1
    fi
    printf '%s\n' '` + breakingJSON + `'
    exit 0
    ;;
  diff-check)
    since="${2#--since=}"
    h=$(git rev-parse HEAD)
    printf '` + diffCheckJSON + `\n' "$since" "$h" "$since" "$h"
    exit 0
    ;;
  diagnostics)
    case " $* " in
      *" --path ` + unwiredFile + ` "*) printf '%s\n' '` + diagUnwired + `' ;;
      *) printf '%s\n' '` + diagClean + `' ;;
    esac
    exit 0
    ;;
  *)
    echo "unexpected devmap args: $*" >&2
    exit 1
    ;;
esac
`
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

// TestPRGateE2EIncrementalBreakingAndDiagnosticsUseMergeBase pins that an
// incremental run (diff base = the last reviewed head) still runs
// breaking-check and structural diagnostics over the whole PR,
// merge_base..head. An incremental range can hide both: a later push can add
// a caller of a signature an earlier, already-reviewed push changed, and it
// can unwire a file an earlier push added without touching that file.
func TestPRGateE2EIncrementalBreakingAndDiagnosticsUseMergeBase(t *testing.T) {
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "b.go", "package app\nfunc B() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	git("checkout", "-b", "feature")
	writeRepoFile(t, repo, "a.go", "package app\nfunc A() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "push 1: add a.go")
	reviewed := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "b.go", "package app\nfunc B() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "push 2: update b.go")
	head := git("rev-parse", "HEAD")

	dcverifyB := makeFakeDCVerifyForPRGate(t, `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["b.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":["b.go"],"coverage_gaps":[],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":1,"substantive_lines":1,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"b.go","added_lines":1,"substantive_lines":1}]}}`)

	run := func(t *testing.T, devmapBin string) (int, prgate.Report, string) {
		t.Helper()
		stdout, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code := dispatch([]string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--last-reviewed-sha", reviewed,
			"--last-merge-base-sha", base,
			"--mode", "enforce",
			"--devmap", devmapBin,
			"--dcverify", dcverifyB,
			"--format", "json",
		})
		restoreErr()
		restoreOut()
		var rep prgate.Report
		if err := json.Unmarshal(stdout.Bytes(), &rep); err != nil {
			t.Fatalf("decode report: %v\nstderr=%s\nstdout=%s", err, stderr.String(), stdout.String())
		}
		if rep.AnalysisMode != prgate.AnalysisModeIncremental || rep.DiffBaseSHA != reviewed || rep.Summary.ChangedFiles != 1 {
			t.Fatalf("want an incremental run over %s..%s with one changed file, got mode=%s diff_base=%s changed=%d", reviewed, head, rep.AnalysisMode, rep.DiffBaseSHA, rep.Summary.ChangedFiles)
		}
		return code, rep, stdout.String()
	}

	t.Run("breaking-check gets the merge-base range", func(t *testing.T) {
		// The diagnostics arm reports nothing unwired: no fake file name matches.
		bin := makeFakeDevmapForMergeBaseScope(t, base, reviewed, head, "b.go", "none.go")
		code, rep, out := run(t, bin)
		if code != prgate.ExitPass || rep.Outcome != prgate.OutcomeSuccess {
			t.Fatalf("exit=%d outcome=%s want pass: breaking-check must be asked for %s..%s\nstdout=%s", code, rep.Outcome, base, head, out)
		}
	})

	t.Run("diagnostics see files only an earlier push changed", func(t *testing.T) {
		// a.go was added by the reviewed push 1 and is outside the
		// incremental range; it is unwired at head.
		bin := makeFakeDevmapForMergeBaseScope(t, base, reviewed, head, "b.go", "a.go")
		code, rep, out := run(t, bin)
		if code != prgate.ExitFail || rep.Outcome != prgate.OutcomeFailure {
			t.Fatalf("exit=%d outcome=%s want failure from the unwired a.go\nstdout=%s", code, rep.Outcome, out)
		}
		found := false
		for _, f := range rep.Findings {
			if f.Path == "a.go" && f.Blocking {
				found = true
			}
		}
		if !found {
			t.Fatalf("want a blocking finding on a.go, got %+v", rep.Findings)
		}
	})
}

func TestPRGateE2ETieredBlastPolicyAndFallbackFlags(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\n// doc update\nfunc Run() int { return 2 }\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	makeBlastDevmap := func(blastJSON string) string {
		t.Helper()
		binDir := t.TempDir()
		bin := filepath.Join(binDir, "devmap")
		script := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest) echo "Usage: devmap manifest --graph-output PATH"; exit 0 ;;
  build) echo '{"nodes":2,"edges":1}'; exit 0 ;;
  status) echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'; exit 0 ;;
  blast) printf '%s\n' '` + blastJSON + `'; exit 0 ;;
` + prGateFakeDevmapAnalysisCases(base, head) + prGateFakeDevmapRangeCases(base, head) + `  *) exit 1 ;;
esac
`
		if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
		return bin
	}

	dcverifyBin := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)

	// 1. impact_incomplete without --full-suite-verified -> exit 2.
	truncBlast := `{"change":"` + base + `..` + head + `","complete":false,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[{"kind":"impact_incomplete","depth":3,"reached":250}]}`
	truncDevmap := makeBlastDevmap(truncBlast)

	stdout1, restoreOut1 := swapStdout(t)
	_, restoreErr1 := swapStderr(t)
	code1 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", truncDevmap, "--dcverify", dcverifyBin, "--format", "json",
	})
	restoreErr1()
	restoreOut1()
	if code1 != prgate.ExitError {
		t.Fatalf("impact_incomplete without fallback exit=%d want 2\nstdout=%s", code1, stdout1.String())
	}

	// 2. impact_incomplete with --full-suite-verified <head> -> exit 0, audited fallback.
	stdout2, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", truncDevmap, "--dcverify", dcverifyBin,
		"--full-suite-verified", head, "--format", "json",
	})
	restoreErr2()
	restoreOut2()
	if code2 != prgate.ExitPass {
		t.Fatalf("impact_incomplete with fallback exit=%d want 0\nstdout=%s", code2, stdout2.String())
	}
	var rep2 prgate.Report
	if err := json.Unmarshal(stdout2.Bytes(), &rep2); err != nil {
		t.Fatal(err)
	}
	if rep2.Outcome != prgate.OutcomeSuccess || !rep2.FullSuiteVerified || rep2.FullSuiteFallback != prgate.FullSuiteFallbackApplied {
		t.Fatalf("fallback report = %+v", rep2)
	}

	// 3. --full-suite-verified with wrong SHA -> exit 2 (full_suite_head_mismatch).
	wrongSHA := strings.Repeat("a", 40)
	stdout3, restoreOut3 := swapStdout(t)
	_, restoreErr3 := swapStderr(t)
	code3 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", truncDevmap, "--dcverify", dcverifyBin,
		"--full-suite-verified", wrongSHA, "--format", "json",
	})
	restoreErr3()
	restoreOut3()
	if code3 != prgate.ExitError {
		t.Fatalf("mismatched --full-suite-verified exit=%d want 2\nstdout=%s", code3, stdout3.String())
	}

	// 4. Malformed --full-suite-verified -> exit 64 (usage).
	_, restoreErr4 := swapStderr(t)
	code4 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--full-suite-verified", "not-a-sha",
	})
	restoreErr4()
	if code4 != prgate.ExitUsage {
		t.Fatalf("malformed --full-suite-verified exit=%d want 64", code4)
	}

	// 5. outside_every_symbol fails closed by default (exit 2, #334), passes
	// under the trusted --allow-incomplete-blast waiver (exit 0), and fails
	// closed with --strict-unattributed even under that waiver (exit 2).
	// Main's #335 made the default an advisory notice that passes; the merge
	// keeps #334's stricter default (see prgate.QualifyBlastWithMapOptions).
	outsideBlast := `{"change":"` + base + `..` + head + `","complete":false,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[],"impacted":[],"tests":[],"unattributed":[{"path":"app.go","reason":{"kind":"outside_every_symbol"}}],"unavailable":[{"kind":"change_unattributed"}]}`
	outsideDevmap := makeBlastDevmap(outsideBlast)

	stdout5, restoreOut5 := swapStdout(t)
	_, restoreErr5 := swapStderr(t)
	code5 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", outsideDevmap, "--dcverify", dcverifyBin, "--format", "json",
	})
	restoreErr5()
	restoreOut5()
	if code5 != prgate.ExitError {
		t.Fatalf("outside_every_symbol default exit=%d want 2\nstdout=%s", code5, stdout5.String())
	}

	stdout5w, restoreOut5w := swapStdout(t)
	_, restoreErr5w := swapStderr(t)
	code5w := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", outsideDevmap, "--dcverify", dcverifyBin,
		"--allow-incomplete-blast", "--format", "json",
	})
	restoreErr5w()
	restoreOut5w()
	if code5w != prgate.ExitPass {
		t.Fatalf("outside_every_symbol --allow-incomplete-blast exit=%d want 0\nstdout=%s", code5w, stdout5w.String())
	}

	stdout6, restoreOut6 := swapStdout(t)
	_, restoreErr6 := swapStderr(t)
	code6 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", outsideDevmap, "--dcverify", dcverifyBin,
		"--strict-unattributed", "--format", "json",
	})
	restoreErr6()
	restoreOut6()
	if code6 != prgate.ExitError {
		t.Fatalf("outside_every_symbol --strict-unattributed exit=%d want 2\nstdout=%s", code6, stdout6.String())
	}

	stdout7, restoreOut7 := swapStdout(t)
	_, restoreErr7 := swapStderr(t)
	code7 := dispatch([]string{
		"pr-gate", "--repo", repo, "--base", base, "--head", head,
		"--devmap", outsideDevmap, "--dcverify", dcverifyBin,
		"--strict-unattributed", "--allow-incomplete-blast", "--format", "json",
	})
	restoreErr7()
	restoreOut7()
	if code7 != prgate.ExitError {
		t.Fatalf("outside_every_symbol --strict-unattributed --allow-incomplete-blast exit=%d want 2\nstdout=%s", code7, stdout7.String())
	}
}
