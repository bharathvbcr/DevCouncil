package verify

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

type stubDiagnosticsClient struct {
	stubStructuralClient
	diag      *devmap.Diagnostics
	diagErr   error
	diagCalls int
	deadCalls int
	cloneCall int
	manCalls  int
}

func (s *stubDiagnosticsClient) Diagnostics(ctx context.Context, opts devmap.DiagnosticsOptions) (*devmap.Diagnostics, error) {
	s.diagCalls++
	return s.diag, s.diagErr
}

func (s *stubDiagnosticsClient) Dead(ctx context.Context) (devmap.DeadResult, error) {
	s.deadCalls++
	return s.stubStructuralClient.Dead(ctx)
}

func (s *stubDiagnosticsClient) Clones(ctx context.Context, opts devmap.ClonesOptions) (*devmap.ClonesResult, error) {
	s.cloneCall++
	return s.stubStructuralClient.Clones(ctx, opts)
}

func (s *stubDiagnosticsClient) StructuralManifest(ctx context.Context) (*devmap.ManifestDiagnostics, error) {
	s.manCalls++
	return s.stubStructuralClient.StructuralManifest(ctx)
}

func TestCollectStructuralDiagnosticsPrimarySkipsFallback(t *testing.T) {
	client := &stubDiagnosticsClient{
		diag: sampleDiagnosticsEnvelope(),
	}

	col := CollectStructuralDiagnosticsWithClient(context.Background(), client, "T-1", []string{"pkg/changed.go"}, "enforce")
	if client.diagCalls != 1 {
		t.Fatalf("expected Diagnostics called once, got %d", client.diagCalls)
	}
	if client.statusCalls != 0 || client.deadCalls != 0 || client.cloneCall != 0 || client.manCalls != 0 {
		t.Fatalf("expected fallback adapter never called on primary success, got status=%d dead=%d clones=%d manifest=%d",
			client.statusCalls, client.deadCalls, client.cloneCall, client.manCalls)
	}
	if col.FallbackUsed || col.FallbackNotice != "" {
		t.Fatalf("expected FallbackUsed=false on primary path, got %+v", col)
	}
	if col.Report == nil || !col.Report.Available || col.Report.Degraded {
		t.Fatalf("unexpected StructuralReport on primary path: %+v", col.Report)
	}
	if col.Report.GenerationID != 5 || col.Report.ScopedFiles != 1 ||
		col.Report.UnwiredFiles != 1 || col.Report.DeadSymbols != 1 ||
		col.Report.StrandedClusters != 1 || col.Report.DuplicateGroups != 1 ||
		col.Report.StructuralBloat != 3 {
		t.Fatalf("unexpected StructuralReport counts: %+v", col.Report)
	}
	if len(col.Gaps) != 7 {
		t.Fatalf("expected 7 gaps across all 5 types, got %d", len(col.Gaps))
	}
}

func TestCollectStructuralDiagnosticsFallbackOnlyOnUnsupportedSubcommand(t *testing.T) {
	st := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 9, NodeCount: 100, EdgeCount: 200, IsFresh: true}

	t.Run("unsupported subcommand triggers fallback", func(t *testing.T) {
		unsupportedErrs := []error{
			errors.New("devmap diagnostics failed: exit status 2 (error: unrecognized subcommand 'diagnostics')"),
			errors.New(`devmap diagnostics failed: exit status 2 (unknown command "diagnostics")`),
			errors.New("devmap diagnostics failed: exit status 2 (error: The subcommand 'diagnostics' wasn't recognized)"),
			errors.New("devmap diagnostics failed: exit status 2 (unknown subcommand: diagnostics)"),
		}
		for _, err := range unsupportedErrs {
			client := &stubDiagnosticsClient{
				stubStructuralClient: stubStructuralClient{
					statuses: []*devmap.Status{st, st},
					dead: devmap.DeadResult{
						Result: devmap.Result[devmap.DeadSymbol]{
							Items: []devmap.DeadSymbol{{FilePath: "pkg/changed.go", Name: "orphan", Confidence: 0.9}},
						},
						Index: st,
					},
					clones:   &devmap.ClonesResult{Index: st},
					manifest: &devmap.ManifestDiagnostics{GenerationID: 9, UnwiredCandidates: []string{"pkg/changed.go"}, Index: st},
				},
				diagErr: err,
			}

			col := CollectStructuralDiagnosticsWithClient(context.Background(), client, "T-FB", []string{"pkg/changed.go"}, "enforce")
			if client.diagCalls != 1 {
				t.Fatalf("err=%q: expected 1 Diagnostics call, got %d", err, client.diagCalls)
			}
			if !col.FallbackUsed || col.FallbackNotice == "" {
				t.Fatalf("err=%q: expected fallback used with notice, got %+v", err, col)
			}
			if client.deadCalls != 1 || client.cloneCall != 1 || client.manCalls != 1 {
				t.Fatalf("err=%q: expected fallback queries called once, got dead=%d clones=%d manifest=%d",
					err, client.deadCalls, client.cloneCall, client.manCalls)
			}
			if col.Report == nil || !col.Report.Available || !col.Report.FallbackUsed || col.Report.FallbackNotice == "" {
				t.Fatalf("err=%q: unexpected fallback StructuralReport: %+v", err, col.Report)
			}
			if col.Report.UnwiredFiles != 1 || col.Report.DeadSymbols != 1 {
				t.Fatalf("err=%q: unexpected fallback counts: %+v", err, col.Report)
			}
			if len(col.Gaps) != 2 {
				t.Fatalf("err=%q: expected 2 fallback gaps, got %d", err, len(col.Gaps))
			}
		}
	})

	t.Run("non-fallback errors fail closed without fallback", func(t *testing.T) {
		nonFallbackErrs := []struct {
			name string
			err  error
		}{
			{"timeout", context.DeadlineExceeded},
			{"canceled", context.Canceled},
			{"crash", errors.New("devmap diagnostics failed: exit status 1 (panic: index corrupted)")},
			{"schema_mismatch", errors.New("devmap diagnostics returned unsupported schema_version 2 (expected 1)")},
			{"unparseable_json", errors.New("devmap diagnostics returned unparseable output: invalid character '<'")},
			{"other_subcommand_text", errors.New("devmap diagnostics failed: exit status 1 (unrecognized subcommand 'other')")},
		}
		for _, tc := range nonFallbackErrs {
			client := &stubDiagnosticsClient{
				stubStructuralClient: stubStructuralClient{statuses: []*devmap.Status{st, st}},
				diagErr:              tc.err,
			}
			col := CollectStructuralDiagnosticsWithClient(context.Background(), client, "T-ERR", []string{"pkg/changed.go"}, "enforce")
			if col.FallbackUsed {
				t.Fatalf("%s: must NOT fall back on %v", tc.name, tc.err)
			}
			if client.statusCalls != 0 || client.deadCalls != 0 || client.cloneCall != 0 || client.manCalls != 0 {
				t.Fatalf("%s: fallback methods must not be called, got status=%d dead=%d clones=%d manifest=%d",
					tc.name, client.statusCalls, client.deadCalls, client.cloneCall, client.manCalls)
			}
			if col.Report == nil || !col.Report.Degraded {
				t.Fatalf("%s: expected degraded StructuralReport, got %+v", tc.name, col.Report)
			}
			if len(col.DegradedReasons) == 0 || !strings.Contains(col.DegradedReasons[0], DegradedDiagnosticsUnavailable) {
				t.Fatalf("%s: expected diagnostics_unavailable degraded reason, got %v", tc.name, col.DegradedReasons)
			}
		}
	})
}

func TestCollectStructuralDiagnosticsFallbackGenerationDriftFailsClosed(t *testing.T) {
	before := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 10, NodeCount: 100, EdgeCount: 200, IsFresh: true}
	drifted := &devmap.Status{DBPath: "/repo/.devmap/devmap.sqlite", GenerationID: 11, NodeCount: 105, EdgeCount: 210, IsFresh: true}

	client := &stubDiagnosticsClient{
		stubStructuralClient: stubStructuralClient{
			statuses: []*devmap.Status{before, drifted},
			dead: devmap.DeadResult{
				Result: devmap.Result[devmap.DeadSymbol]{
					Items: []devmap.DeadSymbol{{FilePath: "pkg/a.go", Name: "f", Confidence: 0.9}},
				},
				Index: before,
			},
			clones:   &devmap.ClonesResult{Index: before},
			manifest: &devmap.ManifestDiagnostics{GenerationID: 10, UnwiredCandidates: []string{"pkg/a.go"}, Index: before},
		},
		diagErr: errors.New("devmap diagnostics failed: exit status 2 (error: unrecognized subcommand 'diagnostics')"),
	}

	col := CollectStructuralDiagnosticsWithClient(context.Background(), client, "T-DRIFT", []string{"pkg/a.go"}, "enforce")
	if !col.FallbackUsed {
		t.Fatalf("expected FallbackUsed=true")
	}
	if len(col.Gaps) != 0 {
		t.Fatalf("expected 0 gaps on generation drift, got %+v", col.Gaps)
	}
	if col.Report == nil || !col.Report.Degraded || !col.Report.GenerationDrift {
		t.Fatalf("expected degraded + generation_drift, got %+v", col.Report)
	}
	if len(col.DegradedReasons) == 0 || !strings.Contains(col.DegradedReasons[0], "devmap_generation_drift") {
		t.Fatalf("expected devmap_generation_drift degraded reason, got %v", col.DegradedReasons)
	}
}

func TestCollectStructuralDiagnosticsOffModeSkipsAll(t *testing.T) {
	client := &stubDiagnosticsClient{diag: sampleDiagnosticsEnvelope()}
	col := CollectStructuralDiagnosticsWithClient(context.Background(), client, "T-OFF", []string{"pkg/changed.go"}, "off")
	if client.diagCalls != 0 || client.statusCalls != 0 || client.deadCalls != 0 {
		t.Fatalf("expected zero calls in off mode, got diag=%d status=%d dead=%d",
			client.diagCalls, client.statusCalls, client.deadCalls)
	}
	if col.Report != nil || len(col.Gaps) != 0 {
		t.Fatalf("expected empty collection in off mode, got %+v", col)
	}
}

func setupVerifyTaskStructuralRepo(t *testing.T) (string, *store.Client) {
	t.Helper()
	git := testsupport.Tool(t, "git")
	root := t.TempDir()
	runGit := func(args ...string) {
		t.Helper()
		cmd := exec.Command(git, args...)
		cmd.Dir = root
		cmd.Env = append(os.Environ(),
			"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@e.invalid",
			"GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@e.invalid",
		)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
	}
	runGit("init", "-q", root)
	if err := os.MkdirAll(filepath.Join(root, "pkg"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "pkg", "a.go"), []byte("package pkg\nfunc A() {}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-qm", "base")
	if err := os.WriteFile(filepath.Join(root, "pkg", "a.go"), []byte("package pkg\nfunc A() {}\nfunc OrphanFn() {}\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, ".devcouncil", "config.yaml"), []byte("gates:\n  mode: enforce\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	dbPath := filepath.Join(root, ".devcouncil", "state.sqlite")
	client := store.New(testsupport.DCStore(t), dbPath)
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	scope, err := json.Marshal(map[string]any{
		"planned_files":  []map[string]string{{"path": "pkg/a.go", "allowed_change": "modify"}},
		"expected_tests": []string{"true"},
	})
	if err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{ID: "T-STRUCT", Title: "structural check", Scope: string(scope)})
	return root, client
}

func writeFakeDevmapScript(t *testing.T, fallback bool, logPath string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("shell script fakes require unix")
	}
	bin := filepath.Join(t.TempDir(), "devmap")
	diagArm := `  diagnostics)
    printf '%s\n' '{"schema_version":1,"generation_id":7,"resolution":"Resolved","scoped_paths":["pkg/a.go"],"dead":{"items":[{"name":"OrphanFn","file_path":"pkg/a.go","confidence":0.95}],"shown":1,"hidden":0,"total":1,"truncated":false,"tokens_used":10,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":["pkg/a.go"],"total":1},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":1,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}'
    exit 0
    ;;
`
	if fallback {
		diagArm = `  diagnostics)
    echo "error: unrecognized subcommand 'diagnostics'" >&2
    exit 2
    ;;
`
	}
	script := `#!/bin/sh
if [ "$1" = "--root" ]; then
  shift 2
fi
if [ "$1" = "--json" ]; then
  shift
fi
echo "$1" >> "` + logPath + `"
case "$1" in
  mcp)
    echo "error: unrecognized subcommand 'mcp'" >&2
    exit 2
    ;;
  status)
    printf '%s\n' '{"db_path":".devcouncil/codeintel/devmap.sqlite","generation_id":7,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"reader_ready":true,"query_ready":true}'
    exit 0
    ;;
  affected)
    printf '%s\n' '{"items":[{"file_path":"pkg/a.go","symbol_name":"A"}],"hidden":0}'
    exit 0
    ;;
  neighbors)
    printf '%s\n' '{"neighbors":[]}'
    exit 0
    ;;
` + diagArm + `  dead)
    printf '%s\n' '{"items":[{"name":"OrphanFn","file_path":"pkg/a.go","confidence":0.95}],"hidden":0,"dead_clusters":[]}'
    exit 0
    ;;
  clones)
    printf '%s\n' '{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"resolution":"Resolved"},"signed_symbols":1,"unsigned_symbols":0}'
    exit 0
    ;;
  manifest)
    out=""
    prev=""
    for arg in "$@"; do
      if [ "$prev" = "--graph-output" ]; then
        out="$arg"
      fi
      prev="$arg"
    done
    if [ -n "$out" ]; then
      mkdir -p "$(dirname "$out")"
      printf '%s\n' '{"generation_id":7,"unwired_candidates":["pkg/a.go"],"unreachable_files":[],"graph_intel":{"god_nodes":[],"circular_imports":[],"hotspots":[]}}' > "$out"
    fi
    printf '%s\n' '{"generation_id":7}'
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

func TestVerifyTaskAndCLIEmitStructuralDiagnosticsPrimaryAndFallback(t *testing.T) {
	for _, tc := range []struct {
		name         string
		fallback     bool
		wantFallback bool
	}{
		{name: "primary", fallback: false, wantFallback: false},
		{name: "fallback", fallback: true, wantFallback: true},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(AllowNoRigorEnv, "1")
			root, client := setupVerifyTaskStructuralRepo(t)
			logPath := filepath.Join(t.TempDir(), "devmap.log")
			bin := writeFakeDevmapScript(t, tc.fallback, logPath)
			t.Setenv(devMapBinaryEnvPrimary, bin)

			// 1. Direct VerifyTask (used by MCP devcouncil_verify_task).
			mcpRes, gaps, err := VerifyTask(context.Background(), root, client, "T-STRUCT", GateState{Mode: "enforce"}, "", "")
			if err != nil {
				t.Fatalf("VerifyTask: %v", err)
			}
			if mcpRes.Structural == nil || !mcpRes.Structural.Available || mcpRes.Structural.Degraded {
				t.Fatalf("expected healthy StructuralReport, got %+v (degraded_reasons=%v)", mcpRes.Structural, mcpRes.DegradedReasons)
			}
			if mcpRes.Structural.FallbackUsed != tc.wantFallback {
				t.Fatalf("FallbackUsed = %v, want %v", mcpRes.Structural.FallbackUsed, tc.wantFallback)
			}
			if tc.wantFallback && mcpRes.Structural.FallbackNotice == "" {
				t.Fatalf("expected non-empty FallbackNotice on fallback path")
			}
			if mcpRes.Structural.UnwiredFiles != 1 || mcpRes.Structural.DeadSymbols != 1 {
				t.Fatalf("unexpected structural counts: %+v", mcpRes.Structural)
			}
			seen := map[string]bool{}
			for _, g := range gaps {
				seen[g.GapType] = true
			}
			if !seen["unwired_file"] || !seen["dead_symbol"] {
				t.Fatalf("expected unwired_file and dead_symbol gaps, got %+v", seen)
			}

			logBytes, err := os.ReadFile(logPath)
			if err != nil {
				t.Fatalf("read devmap log: %v", err)
			}
			logText := string(logBytes)
			if !tc.wantFallback {
				if strings.Contains(logText, "\ndead\n") || strings.Contains(logText, "\nclones\n") {
					t.Fatalf("primary path must not invoke fallback dead/clones commands; log:\n%s", logText)
				}
			} else {
				if !strings.Contains(logText, "dead") || !strings.Contains(logText, "clones") {
					t.Fatalf("fallback path must invoke dead and clones; log:\n%s", logText)
				}
			}

			// 2. CLI RunCLI path surfaces StructuralReport and structural gaps in JSON output.
			outF, err := os.Create(filepath.Join(t.TempDir(), "cli_out.json"))
			if err != nil {
				t.Fatal(err)
			}
			origOut := os.Stdout
			os.Stdout = outF
			code := func() int {
				defer func() { os.Stdout = origOut }()
				return RunCLI(context.Background(), root, client, "T-STRUCT", GateState{Mode: "enforce"}, "", "", true)
			}()
			if _, err := outF.Seek(0, io.SeekStart); err != nil {
				t.Fatal(err)
			}
			outBytes, err := io.ReadAll(outF)
			_ = outF.Close()
			if err != nil {
				t.Fatal(err)
			}
			if code == 0 {
				t.Fatalf("expected non-zero CLI exit code with blocking structural gaps, output:\n%s", string(outBytes))
			}
			var cliRes CLIResult
			if err := json.Unmarshal(outBytes, &cliRes); err != nil {
				t.Fatalf("unmarshal CLI JSON: %v\n%s", err, string(outBytes))
			}
			if len(cliRes.Tasks) != 1 || cliRes.Tasks[0].Structural == nil || !cliRes.Tasks[0].Structural.Available {
				t.Fatalf("expected CLI TaskCLIResult.Structural populated, got %+v", cliRes)
			}
			if cliRes.Tasks[0].Structural.FallbackUsed != tc.wantFallback {
				t.Fatalf("CLI FallbackUsed = %v, want %v", cliRes.Tasks[0].Structural.FallbackUsed, tc.wantFallback)
			}
		})
	}
}
