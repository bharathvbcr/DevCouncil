package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/dc/redact"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/prgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func TestMain(m *testing.M) {
	if os.Getenv("GO_WANT_DCREDACT_HELPER") == "1" {
		os.Exit(runFakeDCRedactHelper())
	}
	var cleanupDir string
	if runtime.GOOS != "windows" {
		if _, err := exec.LookPath("dcredact"); err != nil {
			if self, err := os.Executable(); err == nil {
				if dir, err := os.MkdirTemp("", "devcouncil-fake-dcredact-*"); err == nil {
					wrapper := filepath.Join(dir, "dcredact")
					script := fmt.Sprintf("#!/bin/sh\nexport GO_WANT_DCREDACT_HELPER=1\nexec %q -- \"$@\"\n", self)
					if err := os.WriteFile(wrapper, []byte(script), 0o700); err == nil { // #nosec G306 -- test executable
						cleanupDir = dir
						origPath := os.Getenv("PATH")
						if origPath != "" {
							_ = os.Setenv("PATH", dir+string(os.PathListSeparator)+origPath)
						} else {
							_ = os.Setenv("PATH", dir)
						}
					} else {
						_ = os.RemoveAll(dir)
					}
				}
			}
		}
	}
	code := m.Run()
	if cleanupDir != "" {
		_ = os.RemoveAll(cleanupDir)
	}
	os.Exit(code)
}

func runFakeDCRedactHelper() int {
	subcmd := ""
	for i := 1; i < len(os.Args); i++ {
		if os.Args[i] == "--" {
			if i+1 < len(os.Args) {
				subcmd = os.Args[i+1]
			}
			break
		}
	}
	schemaVersion := redact.SchemaVersion
	switch subcmd {
	case "health":
		reply := redact.HealthReply{
			OK:            true,
			ID:            redact.ComponentID,
			Component:     redact.Identity,
			Version:       "0.0.0-test",
			SchemaVersion: &schemaVersion,
		}
		reply.Limits.MaxRequestBytes = 8 * 1024 * 1024
		reply.Limits.MaxTextBytes = redact.MaxTextBytes
		if err := json.NewEncoder(os.Stdout).Encode(reply); err != nil {
			return 1
		}
		return 0
	case "redact":
		raw, err := io.ReadAll(os.Stdin)
		if err != nil {
			return 1
		}
		var req struct {
			Text string `json:"text"`
		}
		if err := json.Unmarshal(raw, &req); err != nil {
			return 1
		}
		scrubbed, err := redact.ScrubFallback(req.Text)
		if err != nil {
			_ = json.NewEncoder(os.Stdout).Encode(redact.Result{
				OK:           false,
				Error:        err.Error(),
				RedactionRan: false,
			})
			return 2
		}
		reply := redact.Result{
			OK:            true,
			ID:            redact.ComponentID,
			Component:     redact.Identity,
			SchemaVersion: &schemaVersion,
			RedactionRan:  true,
			Text:          scrubbed,
			Kinds:         []string{},
			InputBytes:    len(req.Text),
			OutputBytes:   len(scrubbed),
		}
		if err := json.NewEncoder(os.Stdout).Encode(reply); err != nil {
			return 1
		}
		return 0
	default:
		return 2
	}
}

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
	if runtime.GOOS != "windows" {
		t.Setenv("DCREDACT_BIN", makeFakeDCRedactForPRGate(t))
	}
	return dir, runGit
}

func makeFakeDCRedactForPRGate(t *testing.T) string {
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
n = len(t.encode("utf-8"))
print(json.dumps({"ok": True, "id": "dcredact", "component": "dc-redact", "schema_version": 1, "redaction_ran": True, "text": t, "redacted_lines": 0, "redacted_spans": 0, "kinds": [], "input_bytes": n, "output_bytes": n}))
' "$@"` + "\n"
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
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

// prGateFakeDevmapAnalysisCases returns clean answers for the per-change
// analysis stages pr-gate runs after blast: breaking-check (PR #275),
// preview and shape-check (PR #278). Each records a degraded item when it
// cannot run, so a fake that leaves them out can never reach a pass. Tests
// that exercise one of these stages write their own arm instead; sh takes the
// first matching arm, so this helper is not combined with such an arm.
func prGateFakeDevmapAnalysisCases(baseSHA, headSHA string) string {
	breakingJSON := `{"schema":"dc.breaking_check/v1","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","generation_id":1,"verdict":"pass","blocking_count":0,"advisory_count":0,"broken_callers_count":0,"transitive_broken_callers_count":0,"updated_callers_count":0,"route_mismatches_count":0,"api_impact_high_risk_count":0,"findings":[],"files":[],"route_contracts":[],"degraded":[],"cache_stats":{"range_cache_hit":false,"file_cache_hits":0,"file_cache_misses":2,"files_evaluated":1,"files_skipped_unchanged":0,"extractor_mode":"treesitter"}}`
	previewJSON := `{"file_path":"app.go","parse_status":"Clean","delta_available":true,"file_is_indexed":true,"compared_against":"disk","symbols":[{"symbol_name":"Run","qualified_name":"app.go::Run","kind":"function","change":"BodyChanged"}],"broken_callers":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false}}`
	shapeCheckJSON := `{"checks":[],"mismatch_count":0,"mismatches":[],"scan":{"complete":true}}`
	return "  breaking-check)\n    printf '%s\\n' '" + breakingJSON + "'\n    exit 0\n    ;;\n" +
		"  preview)\n    cat >/dev/null\n    printf '%s\\n' '" + previewJSON + "'\n    exit 0\n    ;;\n" +
		"  shape-check)\n    printf '%s\\n' '" + shapeCheckJSON + "'\n    exit 0\n    ;;\n"
}

// prGateFakeDevmapRangeCases returns the shell case arms a fake devmap needs
// for the two range stages pr-gate requires of a real devmap: diff-check
// (PR #277: an unavailable answer is an error outcome that outranks every
// finding) and diagnostics (PR #305: an unavailable answer is a degraded
// item). Both answers are complete and clean, so a fake that includes them
// leaves the outcome to the stage the test is about.
func prGateFakeDevmapRangeCases(baseSHA, headSHA string) string {
	diffCheckJSON := `{"change":"` + baseSHA + `..` + headSHA + `","base_sha":"` + baseSHA + `","head_sha":"` + headSHA + `","complete":true,"cancelled":false,"files_total":1,"files_checked":1,"files_skipped_non_source":0,"findings":[],"degraded":[]}`
	diagnosticsJSON := `{"schema_version":1,"generation_id":1,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
	return "  diff-check)\n    printf '%s\\n' '" + diffCheckJSON + "'\n    exit 0\n    ;;\n" +
		"  diagnostics)\n    printf '%s\\n' '" + diagnosticsJSON + "'\n    exit 0\n    ;;\n"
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
	for _, line := range strings.Split(strings.TrimSpace(string(callsBytes)), "\n") {
		fields := strings.Fields(line)
		if len(fields) == 0 {
			continue
		}
		if fields[0] == "diagnostics" {
			diagCalls++
		}
		if fields[0] == "dead" || fields[0] == "clones" || (fields[0] == "manifest" && (len(fields) < 2 || fields[1] != "--help")) {
			t.Fatalf("legacy EvaluateStructural subcommand %q was called; calls:\n%s", line, string(callsBytes))
		}
	}
	if diagCalls != 1 {
		t.Fatalf("expected diagnostics to be called exactly once, got %d; calls:\n%s", diagCalls, string(callsBytes))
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
	testsupport.RequireShellFakes(t)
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

	// 1a. Missing dcredact (no --dcredact, unset DCREDACT_BIN, isolated PATH/HOME)
	// MUST fail closed (exit 2) and write NO output files.
	gitBin, err := exec.LookPath("git")
	if err != nil {
		t.Fatal(err)
	}
	isolatedPath := t.TempDir()
	if err := os.Symlink(gitBin, filepath.Join(isolatedPath, filepath.Base(gitBin))); err != nil {
		t.Fatal(err)
	}
	isolatedHome := t.TempDir()
	t.Setenv("DCREDACT_BIN", "")
	t.Setenv("PATH", isolatedPath)
	t.Setenv("HOME", isolatedHome)
	t.Setenv("USERPROFILE", isolatedHome)
	missingOutDir := t.TempDir()
	missingMD := filepath.Join(missingOutDir, "pr-gate.md")
	stdoutMissing, restoreOutMissing := swapStdout(t)
	_, restoreErrMissing := swapStderr(t)
	codeMissing := dispatch([]string{
		"pr-gate",
		"--repo", repo,
		"--base", base,
		"--head", head,
		"--devmap", devmapBin,
		"--dcverify", dcverifyBin,
		"--format", "json",
		"--markdown-out", missingMD,
	})
	restoreErrMissing()
	restoreOutMissing()
	if codeMissing != prgate.ExitError {
		t.Fatalf("missing dcredact exit=%d want 2\nstdout=%s", codeMissing, stdoutMissing.String())
	}
	if _, err := os.Stat(missingMD); !os.IsNotExist(err) {
		t.Fatalf("missing dcredact must not write markdown output file")
	}

	// 1b. Explicit local-only --allow-local-redact-fallback permits pure-Go fallback scrubber.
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
		"--allow-local-redact-fallback",
		"--format", "annotations",
		"--json-out", jsonPath,
		"--markdown-out", mdPath,
		"--sarif-out", sarifPath,
	})
	restoreErr()
	restoreOut()

	if code != prgate.ExitFail {
		t.Fatalf("dcredact scrub exit=%d want 1\nstderr=%s\nstdout=%s", code, stderr.String(), stdout.String())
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

	// 1c. Missing dcredact (empty PATH, unset DCREDACT_BIN, clean HOME) MUST fail
	// closed with ExitError (exit 2) and must not write output files.
	t.Run("missing_dcredact_fails_closed", func(t *testing.T) {
		t.Setenv("DCREDACT_BIN", "")
		t.Setenv("PATH", "")
		t.Setenv("HOME", t.TempDir())
		missingOutDir := t.TempDir()
		missingMD := filepath.Join(missingOutDir, "pr-gate.md")
		stdoutMissing, restoreOutMissing := swapStdout(t)
		_, restoreErrMissing := swapStderr(t)
		codeMissing := dispatch([]string{
			"pr-gate",
			"--repo", repo,
			"--base", base,
			"--head", head,
			"--devmap", devmapBin,
			"--dcverify", dcverifyBin,
			"--format", "json",
			"--markdown-out", missingMD,
		})
		restoreErrMissing()
		restoreOutMissing()
		if codeMissing != prgate.ExitError {
			t.Fatalf("missing dcredact exit=%d want %d\nstdout=%s", codeMissing, prgate.ExitError, stdoutMissing.String())
		}
		if _, err := os.Stat(missingMD); !os.IsNotExist(err) {
			t.Fatalf("missing dcredact must not write markdown output file")
		}
	})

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

func TestResolvePRGateDCRedactFailsClosedWhenMissing(t *testing.T) {
	root := t.TempDir()
	t.Setenv("DCREDACT_BIN", "")
	t.Setenv("PATH", "")
	t.Setenv("HOME", t.TempDir())

	scrubber, err := resolvePRGateDCRedact(root, "", false)
	if err == nil {
		t.Fatalf("resolvePRGateDCRedact(root, \"\", false) with empty PATH returned scrubber=%+v, nil error; want fail-closed error", scrubber)
	}
	if scrubber != nil {
		t.Fatalf("resolvePRGateDCRedact(root, \"\", false) returned non-nil scrubber=%+v alongside err=%v", scrubber, err)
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

func mustReadFile(t *testing.T, path string) string {
	t.Helper()
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("read %s: %v", path, err)
	}
	return string(b)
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

func makeFakeBinDirForPRGateAction(t *testing.T, baseSHA, headSHA, dcverifyReply string) string {
	t.Helper()
	binDir := t.TempDir()
	dmSrc := makeFakeDevmapForPRGate(t, baseSHA, headSHA)
	dcvSrc := makeFakeDCVerifyForPRGate(t, dcverifyReply)
	dcrSrc := makeFakeDCRedactForPRGate(t)
	for _, pair := range [][2]string{
		{dmSrc, filepath.Join(binDir, "devmap")},
		{dcvSrc, filepath.Join(binDir, "dcverify")},
		{dcrSrc, filepath.Join(binDir, "dcredact")},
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

	dcredactBin := makeFakeDCRedactForPRGate(t)

	// 2. post validates artifacts and publishes commit status + sticky comment.
	_, restoreOut2 := swapStdout(t)
	stderr2, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate", "post",
		"--artifacts-dir", artDir,
		"--dcredact", dcredactBin,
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
		"--dcredact", dcredactBin,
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

	// 4. A superseded run has no artifacts. It still puts an error status on the
	// commit, and the command itself succeeds.
	t.Setenv("ANALYSIS_SUPERSEDED", "true")
	_, restoreOut4 := swapStdout(t)
	stderr4, restoreErr4 := swapStderr(t)
	code4 := dispatch([]string{
		"pr-gate", "post",
		"--artifacts-dir", artDir,
		"--dcredact", dcredactBin,
		"--github-repository", "octo/repo",
		"--base-repo-id", "100",
		"--workflow-run-head-sha", headSHA,
		"--workflow-run-head-repo-id", "500",
		"--analysis-result", "success",
		"--github-api-base", ghSrv.URL,
	})
	restoreErr4()
	restoreOut4()
	if code4 != 0 || len(statusStates) != 3 || statusStates[2] != "error" || len(commentBodies) != 1 || !strings.Contains(stderr4.String(), "::notice::") {
		t.Fatalf("superseded: exit %d, statuses %v, %d comments, log %s", code4, statusStates, len(commentBodies), stderr4.String())
	}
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

	// 5. outside_every_symbol passes by default (exit 0) and fails closed with --strict-unattributed (exit 2).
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
	if code5 != prgate.ExitPass {
		t.Fatalf("outside_every_symbol default exit=%d want 0\nstdout=%s", code5, stdout5.String())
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
}

func TestPRGateE2EActionCoverageEnforcementModes(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	repo, git := setupPRGateRepo(t)
	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int { return 1 }\n")
	git("add", ".")
	git("commit", "-m", "base")
	base := git("rev-parse", "HEAD")

	writeRepoFile(t, repo, "app.go", "package app\nfunc Run() int {\n\tx := 1\n\treturn x + 1\n}\n")
	git("add", ".")
	git("commit", "-m", "head")
	head := git("rev-parse", "HEAD")

	// Coverage profile file on disk (outside or inside tmpdir); fake dcverify reports 1 of 2 added lines uncovered (ratio 0.50).
	covFile := filepath.Join(t.TempDir(), "coverage.out")
	if err := os.WriteFile(covFile, []byte("mode: set\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	uncoveredHalfDCVerify := `{"ok":true,"schema_version":2,"files":1,"in_scope":[],"orphans":["app.go"],"untouched_planned":[],"findings":[],"coverage_unmeasured":[],"coverage_gaps":[{"path":"app.go","added_lines":2,"uncovered_lines":[3]}],"coverage_skipped_by_type":[],"stub_ast_parsed_files":1,"runner_hijack_checked":true,"lean_tcb_checked":false,"stub_ast_degraded":[],"binary_scan_degraded":[],"substance":{"added_lines":2,"substantive_lines":2,"trivial":0,"moved":0,"repeated":0,"generated":0,"judged":false,"low":false,"files":[{"path":"app.go","added_lines":2,"substantive_lines":2}]}}`
	binDir := makeFakeBinDirForPRGateAction(t, base, head, uncoveredHalfDCVerify)

	runAction := func(extra ...string) (int, prgate.Report, string) {
		t.Helper()
		outDir := t.TempDir()
		t.Setenv("GITHUB_OUTPUT", "")
		t.Setenv("GITHUB_STEP_SUMMARY", "")
		args := []string{
			"pr-gate", "action",
			"--repo", repo,
			"--workspace", repo,
			"--bin-dir", binDir,
			"--base", base,
			"--head", head,
			"--out-dir", outDir,
			"--post-comment", "false",
			"--post-status", "false",
		}
		args = append(args, extra...)
		stdout, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code := dispatch(args)
		restoreErr()
		restoreOut()
		var rep prgate.Report
		if data, err := os.ReadFile(filepath.Join(outDir, "pr-gate.json")); err == nil {
			_ = json.Unmarshal(data, &rep)
		}
		return code, rep, stdout.String() + "\n" + stderr.String()
	}

	// 1. Default (--enforce-coverage omitted -> "auto") with mode=enforce + --coverage blocks uncovered lines (exit 1).
	code1, rep1, out1 := runAction("--mode", "enforce", "--coverage", covFile)
	if code1 != prgate.ExitFail {
		t.Fatalf("enforce + coverage + default(auto) exit=%d want %d\n%s", code1, prgate.ExitFail, out1)
	}
	if rep1.Outcome != prgate.OutcomeFailure {
		t.Fatalf("enforce + coverage + default(auto) outcome=%q want failure", rep1.Outcome)
	}
	foundBlockingCov := false
	for _, f := range rep1.Findings {
		if f.GapType == "diff_not_exercised" && f.Blocking && f.Path == "app.go" {
			foundBlockingCov = true
		}
	}
	if !foundBlockingCov {
		t.Fatalf("expected blocking diff_not_exercised finding with default(auto), got %+v", rep1.Findings)
	}

	// 2. Explicit --enforce-coverage auto with mode=enforce + --coverage blocks uncovered lines (exit 1).
	code2, _, out2 := runAction("--mode", "enforce", "--coverage", covFile, "--enforce-coverage", "auto")
	if code2 != prgate.ExitFail {
		t.Fatalf("enforce + coverage + auto exit=%d want %d\n%s", code2, prgate.ExitFail, out2)
	}

	// 3. Explicit --enforce-coverage false with mode=enforce + --coverage leaves uncovered lines non-blocking (exit 0).
	code3, rep3, out3 := runAction("--mode", "enforce", "--coverage", covFile, "--enforce-coverage", "false")
	if code3 != prgate.ExitPass {
		t.Fatalf("enforce + coverage + false exit=%d want %d\n%s", code3, prgate.ExitPass, out3)
	}
	if rep3.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("enforce + coverage + false outcome=%q want success", rep3.Outcome)
	}
	foundAdvisoryCov := false
	for _, f := range rep3.Findings {
		if f.GapType == "diff_not_exercised" && !f.Blocking && f.Path == "app.go" {
			foundAdvisoryCov = true
		}
	}
	if !foundAdvisoryCov {
		t.Fatalf("expected non-blocking diff_not_exercised finding with --enforce-coverage false, got %+v", rep3.Findings)
	}

	// 4. --mode advisory + --coverage + --enforce-coverage auto does not block (exit 0).
	code4, rep4, out4 := runAction("--mode", "advisory", "--coverage", covFile, "--enforce-coverage", "auto")
	if code4 != prgate.ExitPass {
		t.Fatalf("advisory + coverage + auto exit=%d want %d\n%s", code4, prgate.ExitPass, out4)
	}
	if rep4.Outcome != prgate.OutcomeSuccess {
		t.Fatalf("advisory + coverage + auto outcome=%q want success", rep4.Outcome)
	}

	// 5. --mode enforce + --coverage + --enforce-coverage true + --min-coverage-ratio 0.5 passes (ratio 0.50 >= 0.50),
	//    while --min-coverage-ratio 0.75 blocks (ratio 0.50 < 0.75).
	code5a, _, out5a := runAction("--mode", "enforce", "--coverage", covFile, "--enforce-coverage", "true", "--min-coverage-ratio", "0.5")
	if code5a != prgate.ExitPass {
		t.Fatalf("enforce + coverage + true + min-ratio=0.5 exit=%d want %d\n%s", code5a, prgate.ExitPass, out5a)
	}
	code5b, _, out5b := runAction("--mode", "enforce", "--coverage", covFile, "--enforce-coverage", "true", "--min-coverage-ratio", "0.75")
	if code5b != prgate.ExitFail {
		t.Fatalf("enforce + coverage + true + min-ratio=0.75 exit=%d want %d\n%s", code5b, prgate.ExitFail, out5b)
	}

	// 6. --mode enforce + omitted --coverage + --enforce-coverage true fails closed when coverage is unmeasured (exit 2).
	unmeasuredBinDir := makeFakeBinDirForPRGateAction(t, base, head, e2eCleanDCVerify)
	t.Setenv("GITHUB_OUTPUT", "")
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	stdout6, restoreOut6 := swapStdout(t)
	stderr6, restoreErr6 := swapStderr(t)
	code6 := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", unmeasuredBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--enforce-coverage", "true",
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr6()
	restoreOut6()
	if code6 != prgate.ExitError {
		t.Fatalf("enforce + no coverage + true exit=%d want %d\nstdout=%s\nstderr=%s", code6, prgate.ExitError, stdout6.String(), stderr6.String())
	}
}

func TestPRGateE2EActionStrictUnattributedAndFullSuiteVerified(t *testing.T) {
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

	makeActionBinDir := func(blastJSON string) string {
		t.Helper()
		binDir := t.TempDir()
		dmScript := `#!/bin/sh
if [ "$1" = "--json" ]; then shift; fi
case "$1" in
  manifest) echo "Usage: devmap manifest --graph-output PATH"; exit 0 ;;
  build) echo '{"nodes":2,"edges":1}'; exit 0 ;;
  status) echo '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":1,"node_count":2,"edge_count":1,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":29,"expected_schema_version":29,"reader_ready":true,"query_ready":true}'; exit 0 ;;
  blast) printf '%s\n' '` + blastJSON + `'; exit 0 ;;
` + prGateFakeDevmapAnalysisCases(base, head) + prGateFakeDevmapRangeCases(base, head) + `  *) exit 1 ;;
esac
`
		if err := os.WriteFile(filepath.Join(binDir, "devmap"), []byte(dmScript), 0o755); err != nil {
			t.Fatal(err)
		}
		dcvSrc := makeFakeDCVerifyForPRGate(t, e2eCleanDCVerify)
		dcvBytes, err := os.ReadFile(dcvSrc)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(binDir, "dcverify"), dcvBytes, 0o755); err != nil {
			t.Fatal(err)
		}
		dcrSrc := makeFakeDCRedactForPRGate(t)
		dcrBytes, err := os.ReadFile(dcrSrc)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(binDir, "dcredact"), dcrBytes, 0o755); err != nil {
			t.Fatal(err)
		}
		return binDir
	}

	// 1. outside_every_symbol passes by default (strict-unattributed=false) and fails closed with --strict-unattributed true (exit 2).
	outsideBlast := `{"change":"` + base + `..` + head + `","complete":false,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[],"impacted":[],"tests":[],"unattributed":[{"path":"app.go","reason":{"kind":"outside_every_symbol"}}],"unavailable":[{"kind":"change_unattributed"}]}`
	outsideBinDir := makeActionBinDir(outsideBlast)
	t.Setenv("GITHUB_OUTPUT", "")
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	_, restoreOut0 := swapStdout(t)
	_, restoreErr0 := swapStderr(t)
	code0 := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", outsideBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr0()
	restoreOut0()
	if code0 != prgate.ExitPass {
		t.Fatalf("action default strict-unattributed exit=%d want 0", code0)
	}

	_, restoreOut1 := swapStdout(t)
	_, restoreErr1 := swapStderr(t)
	code1 := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", outsideBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--strict-unattributed", "true",
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr1()
	restoreOut1()
	if code1 != prgate.ExitError {
		t.Fatalf("action --strict-unattributed true exit=%d want 2", code1)
	}

	// 2. impact_incomplete without --full-suite-verified fails closed (exit 2), with --full-suite-verified <head> passes (exit 0),
	//    and with a mismatched --full-suite-verified SHA fails closed (exit 2).
	truncBlast := `{"change":"` + base + `..` + head + `","complete":false,"changed_files":[{"path":"app.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"app.go","qualified_name":"app.go::Run","start_line":1,"end_line":3}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[{"kind":"impact_incomplete","depth":3,"reached":250}]}`
	truncBinDir := makeActionBinDir(truncBlast)
	t.Setenv("GITHUB_OUTPUT", "")
	t.Setenv("GITHUB_STEP_SUMMARY", "")
	_, restoreOut2a := swapStdout(t)
	_, restoreErr2a := swapStderr(t)
	code2a := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", truncBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr2a()
	restoreOut2a()
	if code2a != prgate.ExitError {
		t.Fatalf("action impact_incomplete without --full-suite-verified exit=%d want 2", code2a)
	}

	outDir2 := t.TempDir()
	_, restoreOut2 := swapStdout(t)
	_, restoreErr2 := swapStderr(t)
	code2 := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", truncBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", outDir2,
		"--full-suite-verified", head,
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr2()
	restoreOut2()
	if code2 != prgate.ExitPass {
		t.Fatalf("action --full-suite-verified <head> exit=%d want 0", code2)
	}
	var rep2 prgate.Report
	if err := json.Unmarshal([]byte(mustReadFile(t, filepath.Join(outDir2, "pr-gate.json"))), &rep2); err != nil {
		t.Fatal(err)
	}
	if !rep2.FullSuiteVerified || rep2.FullSuiteFallback != prgate.FullSuiteFallbackApplied {
		t.Fatalf("expected FullSuiteFallbackApplied, got %+v", rep2)
	}

	_, restoreOut2b := swapStdout(t)
	_, restoreErr2b := swapStderr(t)
	code2b := dispatch([]string{
		"pr-gate", "action",
		"--mode", "enforce",
		"--repo", repo,
		"--workspace", repo,
		"--bin-dir", truncBinDir,
		"--base", base,
		"--head", head,
		"--out-dir", t.TempDir(),
		"--full-suite-verified", strings.Repeat("a", 40),
		"--post-comment", "false",
		"--post-status", "false",
	})
	restoreErr2b()
	restoreOut2b()
	if code2b != prgate.ExitError {
		t.Fatalf("action impact_incomplete with mismatched --full-suite-verified exit=%d want 2", code2b)
	}
}

func TestPRGateActionFailsClosedWithoutDCRedactAndActionYMLRequiresIt(t *testing.T) {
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

	// Construct a binDir containing devmap and dcverify, but deliberately NO dcredact.
	binDir := makeFakeBinDirForPRGateAction(t, base, head, e2eCleanDCVerify)
	if err := os.Remove(filepath.Join(binDir, "dcredact")); err != nil {
		t.Fatal(err)
	}

	outDir := t.TempDir()
	_, restoreOut := swapStdout(t)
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
		t.Fatalf("pr-gate action without dcredact exit=%d want 2\nstderr=%s", code, stderr.String())
	}
	if !strings.Contains(stderr.String(), "dcredact") {
		t.Fatalf("expected stderr to mention dcredact, got: %s", stderr.String())
	}

	// Verify repository action.yml requires dcredact and no longer advertises pure-Go fallback.
	actionPath := filepath.Join("..", "..", "..", "..", "action.yml")
	actionBytes, err := os.ReadFile(actionPath)
	if err != nil {
		t.Fatalf("read action.yml: %v", err)
	}
	actionText := string(actionBytes)
	if strings.Contains(actionText, "uses pure-Go fallback scrubber when omitted") {
		t.Fatal("action.yml still documents pure-Go fallback when dcredact is omitted")
	}
	if !strings.Contains(actionText, `required executable dcredact not found`) {
		t.Fatal("action.yml must fail closed when dcredact is absent")
	}
}

func TestPRGateE2EResolvePRSuperseded(t *testing.T) {
	headSHA := strings.Repeat("a", 40)
	headRepo := 500
	ghSrv := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		_ = json.NewEncoder(w).Encode(map[string]any{
			"number": 88, "state": "closed",
			"head": map[string]any{"sha": headSHA, "repo": map[string]any{"id": headRepo}},
			"base": map[string]any{"sha": strings.Repeat("b", 40), "repo": map[string]any{"id": 100}},
		})
	}))
	defer ghSrv.Close()
	t.Setenv("GITHUB_TOKEN", "ghs_test")

	resolve := func() (code int, meta bool, output, log string) {
		metaPath := filepath.Join(t.TempDir(), "meta.json")
		ghOutput := filepath.Join(t.TempDir(), "output")
		if err := os.WriteFile(ghOutput, nil, 0o644); err != nil {
			t.Fatal(err)
		}
		_, restoreOut := swapStdout(t)
		stderr, restoreErr := swapStderr(t)
		code = dispatch([]string{
			"pr-gate", "resolve-pr",
			"--github-repository", "octo/repo", "--base-repo-id", "100",
			"--head-sha", headSHA, "--head-repo-id", "500",
			"--workflow-run-prs-json", `[{"number":88,"head":{"sha":"` + headSHA + `","repo":{"id":500}},"base":{"repo":{"id":100}}}]`,
			"--meta-out", metaPath, "--github-output", ghOutput, "--github-api-base", ghSrv.URL,
		})
		restoreErr()
		restoreOut()
		_, err := os.Stat(metaPath)
		return code, err == nil, mustReadFile(t, ghOutput), stderr.String()
	}

	code, meta, output, log := resolve()
	if code != 0 || meta || output != "superseded=true\n" || !strings.Contains(log, "::notice::") {
		t.Errorf("closed PR: exit %d, meta %v, output %q, log %q", code, meta, output, log)
	}
	headRepo = 666
	code, meta, output, log = resolve()
	if code == 0 || meta || output != "" || !strings.Contains(log, "::error::") {
		t.Errorf("another repository's PR: exit %d, meta %v, output %q, log %q", code, meta, output, log)
	}
}
