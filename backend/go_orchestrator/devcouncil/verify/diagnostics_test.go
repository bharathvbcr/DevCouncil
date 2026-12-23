package verify

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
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
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func sampleDiagnosticsEnvelope() *devmap.Diagnostics {
	line10 := 10
	gen := 5
	return &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		ScopedPaths:   []string{"pkg/changed.go"},
		Dead: devmap.DiagnosticsDead{
			Resolution: []byte(`"Resolved"`),
			Items: []devmap.DeadSymbol{
				{
					Name:       "OrphanFunc",
					FilePath:   "pkg/changed.go",
					Confidence: 0.9,
					Evidence:   &devmap.DeadEvidence{FirstLine: &line10},
				},
				{
					Name:       "LegacyDeadOutsideScope",
					FilePath:   "legacy/old.go",
					Confidence: 0.95,
				},
			},
			Total: 2,
			DeadClusters: []devmap.DeadCluster{
				{
					ClusterID:  1,
					Size:       2,
					Members:    []string{"pkg/changed.go::CycleA", "pkg/changed.go::CycleB"},
					Confidence: 0.85,
					Reason:     "mutually recursive dead pair",
				},
				{
					ClusterID:  2,
					Size:       2,
					Members:    []string{"legacy/old.go::OldA", "legacy/old.go::OldB"},
					Confidence: 0.85,
				},
			},
		},
		Unwired: devmap.DiagnosticsUnwired{
			Paths: []string{"pkg/changed.go", "legacy/unwired.go"},
			Total: 2,
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Resolution: []byte(`"Resolved"`),
				Items: []devmap.CloneGroup{
					{
						Kind:      "exact",
						Signature: 12345,
						MinNodes:  12,
						Members: []devmap.CloneMember{
							{SymbolName: "DupChanged", QualifiedName: "pkg/changed.go::DupChanged", FilePath: "pkg/changed.go", SpanStart: 20, SpanEnd: 40},
							{SymbolName: "DupOther", QualifiedName: "pkg/other.go::DupOther", FilePath: "pkg/other.go", SpanStart: 5, SpanEnd: 25},
						},
					},
				},
				Total: 1,
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			GodNodes: []devmap.GodNode{
				{ID: "n1", Name: "HugeHub", Path: "pkg/changed.go", FanIn: 20, FanOut: 15, Degree: 35},
			},
			CircularImports: []devmap.ImportCycle{
				{Nodes: []string{"pkg/changed.go", "pkg/other.go"}, Length: 2},
			},
			Hotspots: []devmap.Hotspot{
				{Path: "pkg/changed.go", Churn: 12, FanIn: 9, Score: 108.0},
			},
			HotspotsComputed: true,
		},
	}
}

func TestEvaluateStructuralDiagnosticsScopingAndGapTypes(t *testing.T) {
	diag := sampleDiagnosticsEnvelope()

	res := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/changed.go"}, "enforce")
	if len(res.Degraded) != 0 {
		t.Fatalf("expected no degraded signals for complete envelope, got %+v", res.Degraded)
	}
	if !res.Report.Available || res.Report.Degraded || res.Report.GenerationID != 5 || res.Report.ScopedFiles != 1 {
		t.Fatalf("unexpected report header: %+v", res.Report)
	}
	if res.Report.UnwiredFiles != 1 || res.Report.DeadSymbols != 1 || res.Report.StrandedClusters != 1 || res.Report.DuplicateGroups != 1 || res.Report.StructuralBloat != 3 {
		t.Fatalf("unexpected report counts: %+v", res.Report)
	}

	byType := map[string][]Gap{}
	for _, g := range res.Gaps {
		if g.File != nil && strings.HasPrefix(*g.File, "legacy/") {
			t.Fatalf("out-of-scope legacy file leaked into gaps: %+v", g)
		}
		if strings.Contains(strings.ToLower(g.RecommendedFix), "delete") {
			t.Fatalf("recommended fix must never suggest automatic deletion: %q", g.RecommendedFix)
		}
		byType[g.GapType] = append(byType[g.GapType], g)
	}

	for _, want := range []string{"unwired_file", "dead_symbol", "stranded_code", "duplicate_code", "structural_bloat"} {
		if len(byType[want]) == 0 {
			t.Fatalf("expected gap of type %q, got types %+v", want, byType)
		}
		if cat := dc.CategoryForGapType(want); cat == "" {
			t.Fatalf("dc.CategoryForGapType(%q) returned empty", want)
		}
	}

	// In enforce mode: high-confidence unwired_file, dead_symbol, stranded_code block;
	// duplicate_code and structural_bloat remain advisory.
	if !byType["unwired_file"][0].Blocking {
		t.Fatalf("expected unwired_file to block in enforce mode")
	}
	if !byType["dead_symbol"][0].Blocking {
		t.Fatalf("expected high-confidence dead_symbol to block in enforce mode")
	}
	if !byType["stranded_code"][0].Blocking {
		t.Fatalf("expected high-confidence stranded_code to block in enforce mode")
	}
	if byType["duplicate_code"][0].Blocking {
		t.Fatalf("expected duplicate_code to remain non-blocking")
	}
	for _, g := range byType["structural_bloat"] {
		if g.Blocking {
			t.Fatalf("expected structural_bloat to remain non-blocking: %+v", g)
		}
	}

	// Advisory mode: nothing blocks.
	adv := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/changed.go"}, "advisory")
	for _, g := range adv.Gaps {
		if g.Blocking {
			t.Fatalf("expected non-blocking gap in advisory mode: %+v", g)
		}
	}

	// Off mode: emits nothing.
	off := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/changed.go"}, "off")
	if len(off.Gaps) != 0 || len(off.Degraded) != 0 {
		t.Fatalf("expected empty result in off mode, got %+v", off)
	}

	// Next actions cover every emitted gap type; new structural actions never instruct deletion.
	actions := BuildNextActions(res.Gaps, false)
	if len(actions) == 0 {
		t.Fatalf("expected next actions for structural gaps")
	}
	for _, a := range actions {
		if (a.GapType == "duplicate_code" || a.GapType == "structural_bloat") && strings.Contains(strings.ToLower(a.Action), "delete") {
			t.Fatalf("next action for %s must not instruct deletion: %+v", a.GapType, a)
		}
	}
}

func TestEvaluateStructuralDiagnosticsFailsClosedOnIncomplete(t *testing.T) {
	// 1. Error fails closed.
	errRes := EvaluateStructuralDiagnostics("T-1", nil, errors.New("devmap crashed"), []string{"pkg/a.go"}, "enforce")
	if len(errRes.Degraded) != 1 || errRes.Degraded[0].Code != DegradedDiagnosticsUnavailable {
		t.Fatalf("expected diagnostics_unavailable on error, got %+v", errRes.Degraded)
	}
	if errRes.Report.Available || !errRes.Report.Degraded || len(errRes.Report.DegradedReasons) != 1 {
		t.Fatalf("expected unavailable degraded report on error, got %+v", errRes.Report)
	}

	// 2. Incomplete flags across passes all produce degraded reasons.
	gen := 1
	diag := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Resolved"`),
		GenerationID:  &gen,
		Dead: devmap.DiagnosticsDead{
			WalkIncomplete:         "budget hit",
			DeadClustersIncomplete: "cycle budget hit",
			DeadClustersTruncated:  2,
		},
		Unwired: devmap.DiagnosticsUnwired{
			IncompleteReason: "import graph partial",
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				WalkIncomplete: "clone walk cap",
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			HotspotsComputed:          false,
			HotspotsStatus:            "not_run",
			HotspotsUnavailableReason: "churn disabled",
			IncompleteReason:          "graph intel torn snapshot",
		},
	}
	res := EvaluateStructuralDiagnostics("T-1", diag, nil, []string{"pkg/a.go"}, "enforce")
	codes := map[string]bool{}
	for _, d := range res.Degraded {
		codes[d.Code] = true
	}
	for _, want := range []string{
		DegradedDiagnosticsDeadIncomplete,
		DegradedDiagnosticsDeadClustersIncomplete,
		DegradedDiagnosticsUnwiredIncomplete,
		DegradedDiagnosticsClonesIncomplete,
		DegradedDiagnosticsGraphIntelIncomplete,
	} {
		if !codes[want] {
			t.Fatalf("expected degraded code %q, got %+v", want, res.Degraded)
		}
	}
	noticeCodes := map[string]bool{}
	for _, n := range res.Notices {
		noticeCodes[n.Code] = true
	}
	for _, want := range []string{
		NoticeDiagnosticsDeadTruncated,
		NoticeDiagnosticsHotspotsNotRun,
	} {
		if !noticeCodes[want] {
			t.Fatalf("expected notice code %q, got %+v", want, res.Notices)
		}
	}
	if !res.Report.Available || !res.Report.Degraded || res.Report.GenerationID != 1 || len(res.Report.DegradedReasons) != 5 || len(res.Report.NoticeReasons) != 2 {
		t.Fatalf("expected degraded report with 5 degraded reasons and 2 notice reasons, got %+v", res.Report)
	}
}

func TestEvaluateStructuralDiagnosticsRepoGapVsScopeGapAndExactSpans(t *testing.T) {
	gen := 7
	// 1. Repo-wide gap outside PR scope + display truncation + hotspots not_run
	//    must be notices (Report.Degraded == false), never hard degraded.
	diagRepoOnly := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Available"`),
		GenerationID:  &gen,
		Dead: devmap.DiagnosticsDead{
			WalkIncomplete:        "42 unresolved calls repo-wide",
			RepoCoverageGap:       "42 unresolved calls repo-wide",
			ScopeCoverageGap:      "",
			DeadClustersTruncated: 3,
			Items: []devmap.DeadSymbol{
				{
					FilePath:   "pkg/a.go",
					Name:       "unusedHelper",
					Confidence: 0.9,
					SpanStart:  14,
					SpanEnd:    20,
				},
			},
			DeadClusters: []devmap.DeadCluster{
				{
					ClusterID: 1,
					Members:   []string{"pkg/a.go::cycleA", "pkg/a.go::cycleB"},
					MemberSpans: []devmap.DeadClusterMember{
						{ID: "pkg/a.go::cycleA", FilePath: "pkg/a.go", SymbolName: "cycleA", SpanStart: 28, SpanEnd: 31},
						{ID: "pkg/a.go::cycleB", FilePath: "pkg/a.go", SymbolName: "cycleB", SpanStart: 33, SpanEnd: 36},
					},
					Size:       2,
					Confidence: 0.5,
				},
			},
		},
		Clones: devmap.DiagnosticsClones{
			Groups: devmap.DiagnosticsCloneGroups{
				Truncated: true,
				Hidden:    4,
				Items: []devmap.CloneGroup{
					{
						Kind:      "Exact",
						Signature: 0xabc,
						MinNodes:  20,
						Members: []devmap.CloneMember{
							{FilePath: "pkg/a.go", SymbolName: "dupA", SpanStart: 400, SpanEnd: 520, StartLine: 45, EndLine: 55},
							{FilePath: "pkg/b.go", SymbolName: "dupB", SpanStart: 100, SpanEnd: 220, StartLine: 10, EndLine: 20},
						},
					},
				},
			},
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{
			HotspotsComputed:          false,
			HotspotsStatus:            "not_run",
			HotspotsUnavailableReason: "churn skipped by caller (--no-churn)",
			DisplayTruncated:          true,
			GodNodesTruncated:         true,
			GodNodes: []devmap.GodNode{
				{ID: "pkg/a.go::Hub", Path: "pkg/a.go", Name: "Hub", Degree: 50, FanIn: 25, FanOut: 25, SpanStart: 72, SpanEnd: 110},
			},
		},
	}
	res := EvaluateStructuralDiagnostics("T-2", diagRepoOnly, nil, []string{"pkg/a.go"}, "enforce")
	if res.Report.Degraded || len(res.Degraded) != 0 {
		t.Fatalf("expected zero degraded signals for repo-only gap + display truncations + hotspots not_run, got degraded=%+v", res.Degraded)
	}
	gotNotices := map[string]bool{}
	for _, n := range res.Notices {
		gotNotices[n.Code] = true
	}
	for _, want := range []string{
		NoticeDiagnosticsRepoCoverageGap,
		NoticeDiagnosticsDeadTruncated,
		NoticeDiagnosticsClonesTruncated,
		NoticeDiagnosticsHotspotsNotRun,
		NoticeDiagnosticsGraphIntelTruncated,
	} {
		if !gotNotices[want] {
			t.Fatalf("expected notice %q, got %+v", want, res.Notices)
		}
	}
	lineByType := map[string]int{}
	for _, g := range res.Gaps {
		if g.Line != nil {
			lineByType[g.GapType] = *g.Line
		}
	}
	if lineByType["dead_symbol"] != 14 {
		t.Fatalf("expected dead_symbol line 14, got %d", lineByType["dead_symbol"])
	}
	if lineByType["stranded_code"] != 28 {
		t.Fatalf("expected stranded_code line 28, got %d", lineByType["stranded_code"])
	}
	if lineByType["duplicate_code"] != 45 {
		t.Fatalf("expected duplicate_code line 45 (StartLine, not byte offset), got %d", lineByType["duplicate_code"])
	}
	if lineByType["structural_bloat"] != 72 {
		t.Fatalf("expected god_node structural_bloat line 72, got %d", lineByType["structural_bloat"])
	}

	// 2. Scope-touching coverage gap MUST fail closed as DegradedDiagnosticsDeadIncomplete.
	diagScoped := &devmap.Diagnostics{
		SchemaVersion: 1,
		Resolution:    []byte(`"Available"`),
		GenerationID:  &gen,
		Dead: devmap.DiagnosticsDead{
			WalkIncomplete:   "1 unresolved call in pkg/a.go",
			RepoCoverageGap:  "1 unresolved call in pkg/a.go",
			ScopeCoverageGap: "1 unresolved call touches scoped files",
		},
		GraphIntel: devmap.DiagnosticsGraphIntel{HotspotsComputed: true, HotspotsStatus: "computed"},
	}
	resScoped := EvaluateStructuralDiagnostics("T-3", diagScoped, nil, []string{"pkg/a.go"}, "enforce")
	if !resScoped.Report.Degraded || len(resScoped.Degraded) != 1 || resScoped.Degraded[0].Code != DegradedDiagnosticsDeadIncomplete {
		t.Fatalf("expected scope_coverage_gap to degrade fail-closed, got degraded=%+v notices=%+v", resScoped.Degraded, resScoped.Notices)
	}
}

type panicStructuralClient struct{}

func (panicStructuralClient) Status(context.Context) (*devmap.Status, error) {
	panic("EvaluateStructural must not be called when DevMapDiagnostics is set")
}
func (panicStructuralClient) Dead(context.Context) (devmap.DeadResult, error) {
	panic("EvaluateStructural must not be called when DevMapDiagnostics is set")
}
func (panicStructuralClient) Clones(context.Context, devmap.ClonesOptions) (*devmap.ClonesResult, error) {
	panic("EvaluateStructural must not be called when DevMapDiagnostics is set")
}
func (panicStructuralClient) StructuralManifest(context.Context) (*devmap.ManifestDiagnostics, error) {
	panic("EvaluateStructural must not be called when DevMapDiagnostics is set")
}

func TestVerifyRunMutualExclusionAndStructuralReport(t *testing.T) {
	diag := sampleDiagnosticsEnvelope()
	task := &store.Task{
		ID:    "T-MUTEX",
		Title: "Ensure mutual exclusion between diagnostics and legacy structural",
	}
	gaps, meta := Run(context.Background(), Input{
		Root:              t.TempDir(),
		Task:              task,
		GateMode:          "enforce",
		ChangedFiles:      []string{"pkg/changed.go"},
		DiffContent:       "diff --git a/pkg/changed.go b/pkg/changed.go\n+func x() {}\n",
		WorkPresent:       true,
		DevMapDiagnostics: diag,
		DevMap:            panicStructuralClient{},
	})
	if meta.Structural == nil {
		t.Fatalf("expected meta.Structural to be populated from EvaluateStructuralDiagnostics")
	}
	if !meta.Structural.Available || meta.Structural.GenerationID != 5 ||
		meta.Structural.UnwiredFiles != 1 || meta.Structural.DeadSymbols != 1 ||
		meta.Structural.StrandedClusters != 1 || meta.Structural.DuplicateGroups != 1 ||
		meta.Structural.StructuralBloat != 3 {
		t.Fatalf("unexpected meta.Structural: %+v", meta.Structural)
	}
	seenIDs := map[string]bool{}
	for _, g := range gaps {
		if seenIDs[g.ID] {
			t.Fatalf("duplicate gap emitted: %+v", g)
		}
		seenIDs[g.ID] = true
	}
	mcp := ToMCP(task.ID, gaps, meta)
	if mcp.Structural == nil || mcp.Structural.DeadSymbols != 1 || mcp.Structural.UnwiredFiles != 1 {
		t.Fatalf("MCPResult.Structural not preserved: %+v", mcp.Structural)
	}
	cliTask := ToCLITask(task.ID, gaps, meta)
	if cliTask.Structural == nil || cliTask.Structural.DeadSymbols != 1 || cliTask.Structural.UnwiredFiles != 1 {
		t.Fatalf("TaskCLIResult.Structural not preserved: %+v", cliTask.Structural)
	}
}

func setupTempGitRepoForVerifyTask(t *testing.T) (string, func(args ...string)) {
	t.Helper()
	dir := t.TempDir()
	runGit := func(args ...string) {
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
	}
	runGit("init", "-b", "main")
	if err := os.MkdirAll(filepath.Join(dir, "pkg"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	runGit("add", ".")
	runGit("commit", "-m", "initial")
	return dir, runGit
}

func makeFakeStoreForVerifyTask(t *testing.T, task *store.Task) *store.Client {
	t.Helper()
	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	planned := make([]map[string]string, 0, len(task.PlannedFiles))
	for _, pf := range task.PlannedFiles {
		planned = append(planned, map[string]string{
			"path":           pf.Path,
			"allowed_change": string(pf.AllowedChange),
		})
	}
	scope, err := json.Marshal(map[string]any{
		"planned_files":  planned,
		"expected_tests": task.ExpectedTests,
	})
	if err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:    task.ID,
		Title: task.Title,
		Scope: string(scope),
	})
	return client
}

func TestVerifyTaskRunsDevMapDiagnosticsEndToEnd(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell fake helpers")
	}

	diagBytes, err := json.Marshal(sampleDiagnosticsEnvelope())
	if err != nil {
		t.Fatal(err)
	}
	diagJSON := string(diagBytes)

	t.Run("scoped_findings_and_structural_report", func(t *testing.T) {
		root, _ := setupTempGitRepoForVerifyTask(t)
		if err := os.WriteFile(filepath.Join(root, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\nfunc OrphanFunc() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		logFile := filepath.Join(t.TempDir(), "devmap.log")
		bin := writeFakeDevMap(t, `
echo "$*" >> "`+logFile+`"
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/codeintel.db","generation_id":5,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":3,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'
      exit 0
      ;;
    affected)
      echo '{"targets":["pkg/changed.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'
      exit 0
      ;;
    diagnostics)
      printf '%s\n' '`+diagJSON+`'
      exit 0
      ;;
  esac
done
echo '{}'
`)
		t.Setenv("MANVI_MAP_BINARY", bin)
		t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
		task := &store.Task{
			ID:            "T-DIAG-1",
			Title:         "Verify structural diagnostics in VerifyTask",
			PlannedFiles:  []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
			ExpectedTests: []string{"true"},
		}
		sc := makeFakeStoreForVerifyTask(t, task)
		t.Cleanup(sc.Close)

		res, gaps, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask: %v", err)
		}
		if res.Passed || res.Status != "blocked" {
			t.Fatalf("expected blocked status from structural gaps, got passed=%v status=%q", res.Passed, res.Status)
		}
		if res.Structural == nil || !res.Structural.Available || res.Structural.GenerationID != 5 ||
			res.Structural.UnwiredFiles != 1 || res.Structural.DeadSymbols != 1 ||
			res.Structural.StrandedClusters != 1 || res.Structural.DuplicateGroups != 1 ||
			res.Structural.StructuralBloat != 3 {
			t.Fatalf("unexpected MCPResult.Structural: %+v", res.Structural)
		}
		gotTypes := map[string]bool{}
		for _, g := range gaps {
			gotTypes[g.GapType] = true
		}
		for _, want := range []string{"unwired_file", "dead_symbol", "stranded_code", "duplicate_code", "structural_bloat"} {
			if !gotTypes[want] {
				t.Fatalf("expected gap type %q from VerifyTask, got %+v", want, gotTypes)
			}
		}
		logged, err := os.ReadFile(logFile)
		if err != nil {
			t.Fatalf("read devmap log: %v", err)
		}
		if !strings.Contains(string(logged), "diagnostics") || !strings.Contains(string(logged), "--path pkg/changed.go") {
			t.Fatalf("expected diagnostics scoped to --path pkg/changed.go, got:\n%s", string(logged))
		}
	})

	t.Run("failing_diagnostics_marks_degraded", func(t *testing.T) {
		root, _ := setupTempGitRepoForVerifyTask(t)
		if err := os.WriteFile(filepath.Join(root, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\nfunc Added() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/codeintel.db","generation_id":5,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":3,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'
      exit 0
      ;;
    affected)
      echo '{"targets":["pkg/changed.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'
      exit 0
      ;;
    diagnostics)
      echo "diagnostics failed" >&2
      exit 1
      ;;
  esac
done
echo '{}'
`)
		t.Setenv("MANVI_MAP_BINARY", bin)
		t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
		task := &store.Task{
			ID:            "T-DIAG-FAIL",
			Title:         "Failing diagnostics degrades",
			PlannedFiles:  []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
			ExpectedTests: []string{"true"},
		}
		sc := makeFakeStoreForVerifyTask(t, task)
		t.Cleanup(sc.Close)

		res, _, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask: %v", err)
		}
		if res.Passed || res.Status != "degraded" {
			t.Fatalf("expected degraded status on failing diagnostics, got passed=%v status=%q reasons=%v", res.Passed, res.Status, res.DegradedReasons)
		}
		foundDiagReason := false
		for _, r := range res.DegradedReasons {
			if strings.HasPrefix(r, DegradedDiagnosticsUnavailable) {
				foundDiagReason = true
			}
		}
		if !foundDiagReason {
			t.Fatalf("expected %s in DegradedReasons, got %v", DegradedDiagnosticsUnavailable, res.DegradedReasons)
		}
		if res.Structural == nil || !res.Structural.Degraded || res.Structural.Available {
			t.Fatalf("expected degraded unavailable StructuralReport, got %+v", res.Structural)
		}
	})

	t.Run("incomplete_diagnostics_marks_degraded", func(t *testing.T) {
		root, _ := setupTempGitRepoForVerifyTask(t)
		if err := os.WriteFile(filepath.Join(root, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\nfunc Added() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		incompleteJSON := `{"schema_version":1,"generation_id":2,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","walk_incomplete":"budget exceeded","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
		bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/codeintel.db","generation_id":2,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":4,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'
      exit 0
      ;;
    affected)
      echo '{"targets":["pkg/changed.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'
      exit 0
      ;;
    diagnostics)
      printf '%s\n' '`+incompleteJSON+`'
      exit 0
      ;;
  esac
done
echo '{}'
`)
		t.Setenv("MANVI_MAP_BINARY", bin)
		t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
		task := &store.Task{
			ID:            "T-DIAG-INCOMPLETE",
			Title:         "Incomplete diagnostics degrades",
			PlannedFiles:  []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
			ExpectedTests: []string{"true"},
		}
		sc := makeFakeStoreForVerifyTask(t, task)
		t.Cleanup(sc.Close)

		res, _, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask: %v", err)
		}
		if res.Passed || res.Status != "degraded" {
			t.Fatalf("expected degraded status on incomplete diagnostics, got passed=%v status=%q reasons=%v", res.Passed, res.Status, res.DegradedReasons)
		}
		foundDeadIncomplete := false
		for _, r := range res.DegradedReasons {
			if strings.HasPrefix(r, DegradedDiagnosticsDeadIncomplete) {
				foundDeadIncomplete = true
			}
		}
		if !foundDeadIncomplete {
			t.Fatalf("expected %s in DegradedReasons, got %v", DegradedDiagnosticsDeadIncomplete, res.DegradedReasons)
		}
	})

	t.Run("index_present_but_client_nil_fails_closed", func(t *testing.T) {
		root, _ := setupTempGitRepoForVerifyTask(t)
		if err := os.WriteFile(filepath.Join(root, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\nfunc Added() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		// Create a DevMap index artifact so HasDevMapIndex(root) is true,
		// while ensuring no devmap binary can be resolved.
		graphDir := filepath.Join(root, ".devmap", "graph")
		if err := os.MkdirAll(graphDir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(graphDir, "code_graph.json"), []byte(`{"nodes":[]}`), 0o600); err != nil {
			t.Fatal(err)
		}
		t.Setenv("MANVI_MAP_BINARY", "")
		t.Setenv("DEVMAP_BIN", "")
		t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
		// Restrict PATH to git/sh/true only (no devmap binary).
		emptyBin := t.TempDir()
		for _, tool := range []string{"git", "sh", "true"} {
			if p, err := exec.LookPath(tool); err == nil {
				_ = os.Symlink(p, filepath.Join(emptyBin, tool))
			}
		}
		t.Setenv("PATH", emptyBin)
		t.Setenv("HOME", t.TempDir())

		task := &store.Task{
			ID:            "T-DIAG-NILCLIENT",
			Title:         "Nil client with index fails closed",
			PlannedFiles:  []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
			ExpectedTests: []string{"true"},
		}
		sc := makeFakeStoreForVerifyTask(t, task)
		t.Cleanup(sc.Close)

		res, _, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask: %v", err)
		}
		if res.Passed || res.Status != "degraded" {
			t.Fatalf("expected degraded status when DevMapClient is nil with index present, got passed=%v status=%q reasons=%v", res.Passed, res.Status, res.DegradedReasons)
		}
		foundDiagUnavailable := false
		for _, r := range res.DegradedReasons {
			if strings.HasPrefix(r, DegradedDiagnosticsUnavailable) {
				foundDiagUnavailable = true
			}
		}
		if !foundDiagUnavailable {
			t.Fatalf("expected %s in DegradedReasons, got %v", DegradedDiagnosticsUnavailable, res.DegradedReasons)
		}
	})

	t.Run("no_index_no_override_does_not_degrade", func(t *testing.T) {
		root, _ := setupTempGitRepoForVerifyTask(t)
		if err := os.WriteFile(filepath.Join(root, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\nfunc Added() {}\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		t.Setenv("MANVI_MAP_BINARY", "")
		t.Setenv("DEVMAP_BIN", "")
		t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")

		task := &store.Task{
			ID:            "T-DIAG-NOINDEX",
			Title:         "No devmap index does not degrade",
			PlannedFiles:  []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
			ExpectedTests: []string{"true"},
		}
		sc := makeFakeStoreForVerifyTask(t, task)
		t.Cleanup(sc.Close)

		res, _, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask: %v", err)
		}
		if !res.Passed || res.Status != "verified" {
			t.Fatalf("expected verified pass without devmap index or override, got passed=%v status=%q reasons=%v", res.Passed, res.Status, res.DegradedReasons)
		}
		if res.Structural != nil {
			t.Fatalf("expected nil Structural when no devmap index/override exists, got %+v", res.Structural)
		}
	})

	t.Run("empty_diff_falls_back_to_planned_files_and_off_skips", func(t *testing.T) {
		root, _ := setupTempGitRepoForVerifyTask(t)
		logFile := filepath.Join(t.TempDir(), "devmap.log")
		cleanDiag := `{"schema_version":1,"generation_id":3,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`
		bin := writeFakeDevMap(t, `
echo "$*" >> "`+logFile+`"
for arg in "$@"; do
  case "$arg" in
    diagnostics)
      printf '%s\n' '`+cleanDiag+`'
      exit 0
      ;;
  esac
done
echo '{}'
`)
		t.Setenv("MANVI_MAP_BINARY", bin)
		t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
		task := &store.Task{
			ID:           "T-DIAG-PLANNED",
			Title:        "Fallback to planned files when diff is empty",
			PlannedFiles: []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
		}
		sc := makeFakeStoreForVerifyTask(t, task)
		t.Cleanup(sc.Close)

		// GateMode=off must not invoke diagnostics.
		_, _, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "off"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask(off): %v", err)
		}
		if logged, _ := os.ReadFile(logFile); strings.Contains(string(logged), "diagnostics") {
			t.Fatalf("gate.Mode=off must not call dm.Diagnostics, log:\n%s", string(logged))
		}

		// GateMode=enforce with empty diff scopes to plannedExpectingChange.
		_, _, err = VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
		if err != nil {
			t.Fatalf("VerifyTask(enforce): %v", err)
		}
		logged, err := os.ReadFile(logFile)
		if err != nil {
			t.Fatalf("read devmap log: %v", err)
		}
		if !strings.Contains(string(logged), "diagnostics") || !strings.Contains(string(logged), "--path pkg/changed.go") {
			t.Fatalf("expected fallback --path pkg/changed.go when diff is empty, got:\n%s", string(logged))
		}
	})
}

func TestVerifyRunIntegratesStructuralDiagnostics(t *testing.T) {
	diag := sampleDiagnosticsEnvelope()
	task := &store.Task{
		ID:    "T-42",
		Title: "Wire structural diagnostics",
	}
	gaps, meta := Run(context.Background(), Input{
		Root:              t.TempDir(),
		Task:              task,
		GateMode:          "enforce",
		ChangedFiles:      []string{"pkg/changed.go"},
		DiffContent:       "diff --git a/pkg/changed.go b/pkg/changed.go\n+func x() {}\n",
		WorkPresent:       true,
		DevMapDiagnostics: diag,
	})
	foundUnwired := false
	hasBlocking := false
	for _, g := range gaps {
		if g.GapType == "unwired_file" {
			foundUnwired = true
		}
		if g.Blocking {
			hasBlocking = true
		}
	}
	if !foundUnwired || !hasBlocking {
		t.Fatalf("expected blocking unwired_file gap in verify.Run result, got gaps=%+v meta=%+v", gaps, meta)
	}

	// Fail closed when diagnostics error is passed.
	_, degradedMeta := Run(context.Background(), Input{
		Root:                 t.TempDir(),
		Task:                 task,
		GateMode:             "enforce",
		ChangedFiles:         []string{"pkg/changed.go"},
		DiffContent:          "diff --git a/pkg/changed.go b/pkg/changed.go\n+func x() {}\n",
		WorkPresent:          true,
		DevMapDiagnosticsErr: errors.New("binary missing"),
	})
	if len(degradedMeta.DegradedReasons) == 0 {
		t.Fatalf("expected degraded reasons in verify.Run when DevMapDiagnosticsErr is set")
	}
}

func TestVerifyTaskRunsConeAndDiagnosticsWithSQLiteStoreOnlyAndReachesDCEvidence(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell fake helpers")
	}

	root, _ := setupTempGitRepoForVerifyTask(t)
	if err := os.WriteFile(filepath.Join(root, "pkg", "changed.go"), []byte("package pkg\nfunc Init() {}\nfunc Added() {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	// Create ONLY <stateDir>/codeintel/devmap.sqlite (no legacy JSON files or codeintel.db).
	sqlitePath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
	if err := os.MkdirAll(filepath.Dir(sqlitePath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sqlitePath, []byte("sqlite"), 0o600); err != nil {
		t.Fatal(err)
	}
	if !HasDevMapIndex(root) {
		t.Fatalf("expected HasDevMapIndex(root)=true with only %s", sqlitePath)
	}

	logFile := filepath.Join(t.TempDir(), "devmap.log")
	incompleteDiagJSON := `{"schema_version":1,"generation_id":7,"resolution":"Resolved","dead":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved","walk_incomplete":"budget exceeded","dead_clusters":[]},"unwired":{"paths":[],"total":0},"clones":{"groups":{"items":[],"shown":0,"hidden":0,"total":0,"truncated":false,"tokens_used":0,"resolution":"Resolved"},"signed_symbols":0,"unsigned_symbols":0},"graph_intel":{"god_nodes":[],"god_nodes_total":0,"god_nodes_truncated":false,"circular_imports":[],"circular_imports_total":0,"circular_imports_truncated":false,"hotspots":[],"hotspots_total":0,"hotspots_truncated":false,"hotspots_computed":true,"hotspots_churn_truncated":false}}`

	// Place fake devmap on PATH without setting MANVI_MAP_BINARY or DEVMAP_BIN
	// so HasDevMapIndex(root) is the sole gate enabling DevMap execution.
	fakeBinDir := t.TempDir()
	fakeDevMap := filepath.Join(fakeBinDir, "devmap")
	script := `#!/bin/sh
echo "$*" >> "` + logFile + `"
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"` + sqlitePath + `","generation_id":7,"node_count":10,"edge_count":5,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":4,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'
      exit 0
      ;;
    affected)
      echo '{"targets":["pkg/changed.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'
      exit 0
      ;;
    diagnostics)
      printf '%s\n' '` + incompleteDiagJSON + `'
      exit 0
      ;;
    mcp)
      exit 1
      ;;
  esac
done
echo '{}'
`
	if err := os.WriteFile(fakeDevMap, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DEVMAP_HOME", "")
	t.Setenv("MANVI_MAP_BINARY", "")
	t.Setenv("DEVMAP_BIN", "")
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	t.Setenv("PATH", fakeBinDir+string(os.PathListSeparator)+os.Getenv("PATH"))

	task := &store.Task{
		ID:            "T-SQLITE-E2E",
		Title:         "SQLite index discovery and dc-evidence incomplete verdict",
		PlannedFiles:  []dc.PlannedFile{{Path: "pkg/changed.go", AllowedChange: dc.ChangeModify}},
		ExpectedTests: []string{"true"},
	}
	sc := makeFakeStoreForVerifyTask(t, task)
	t.Cleanup(sc.Close)

	res, _, err := VerifyTask(context.Background(), root, sc, task.ID, GateState{Mode: "enforce"}, SandboxLocal, "")
	if err != nil {
		t.Fatalf("VerifyTask: %v", err)
	}
	if res.Passed || res.Status != "degraded" {
		t.Fatalf("expected degraded status from incomplete diagnostics, got passed=%v status=%q reasons=%v", res.Passed, res.Status, res.DegradedReasons)
	}
	if res.Structural == nil || !res.Structural.Degraded || len(res.Structural.DegradedReasons) == 0 {
		t.Fatalf("expected degraded StructuralReport, got %+v", res.Structural)
	}

	logged, err := os.ReadFile(logFile)
	if err != nil {
		t.Fatalf("read devmap log: %v", err)
	}
	logStr := string(logged)
	if !strings.Contains(logStr, "affected") {
		t.Fatalf("expected CollectDevMapCone (affected) to execute, log:\n%s", logStr)
	}
	if !strings.Contains(logStr, "diagnostics") {
		t.Fatalf("expected dm.Diagnostics to execute, log:\n%s", logStr)
	}

	// Project the degraded StructuralReport from VerifyTask into a dc-evidence
	// bundle's final observation and verify via real `dcverify evidence-check`
	// that `rust/dc-evidence` returns Verdict::Incomplete. macOS's temporary
	// directory is behind a symlink, which dcverify refuses.
	evDir, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	contractBytes := []byte(`{
  "schema_version": 1,
  "id": "verify-structural-diagnostics",
  "criteria": [
    {
      "id": "task-verified",
      "fact": "verify.completed",
      "required": true,
      "predicate": {
        "op": "equals",
        "value": true
      }
    }
  ]
}`)
	contractPath := filepath.Join(evDir, "contract.json")
	if err := os.WriteFile(contractPath, contractBytes, 0o600); err != nil {
		t.Fatal(err)
	}
	contractHashSum := sha256.Sum256(contractBytes)
	contractSHA := hex.EncodeToString(contractHashSum[:])
	capabilitySHA := strings.Repeat("c", 64)

	facts := res.Structural.ObservationFacts()
	facts["verify.completed"] = true
	bundleDoc := map[string]any{
		"schema_version":    1,
		"run_id":            "run-e2e-diag",
		"session_id":        "verify-1",
		"epoch":             1,
		"contract_sha256":   contractSHA,
		"capability_sha256": capabilitySHA,
		"journal_complete":  true,
		"degraded":          []any{},
		"actions": []map[string]any{
			{"id": "verify-1", "sequence": 1, "disposition": "succeeded"},
		},
		"observations": []map[string]any{
			{
				"sequence":        2,
				"run_id":          "run-e2e-diag",
				"session_id":      "verify-1",
				"epoch":           1,
				"after_action_id": "verify-1",
				"facts":           facts,
				"artifact_ids":    []string{},
			},
		},
		"artifacts":     []any{},
		"interventions": []any{},
		"human_actions": []any{},
		"recoveries":    []any{},
		"locator_hits":  []any{},
	}
	bundleBytes, err := json.Marshal(bundleDoc)
	if err != nil {
		t.Fatalf("marshal bundle: %v", err)
	}
	bundlePath := filepath.Join(evDir, "bundle.json")
	if err := os.WriteFile(bundlePath, bundleBytes, 0o600); err != nil {
		t.Fatal(err)
	}

	dcv := dcverify.New(testsupport.DCVerify(t), evDir)
	dcv.Timeout = 60 * time.Second
	evRes, err := dcv.EvidenceCheck(context.Background(), dcverify.EvidenceCheckRequest{
		Contract:                 contractPath,
		Bundle:                   bundlePath,
		ArtifactsRoot:            evDir,
		ExpectedContractSHA256:   contractSHA,
		ExpectedCapabilitySHA256: capabilitySHA,
		ExpectedRunID:            "run-e2e-diag",
		ExpectedSessionID:        "verify-1",
		ExpectedEpoch:            1,
	})
	if err != nil {
		t.Fatalf("dcverify EvidenceCheck: %v", err)
	}
	if evRes.Verdict != dcverify.EvidenceVerdictIncomplete {
		t.Fatalf("dc-evidence verdict = %q, want %q (issues=%+v)", evRes.Verdict, dcverify.EvidenceVerdictIncomplete, evRes.Issues)
	}
	foundIssue := false
	for _, iss := range evRes.Issues {
		if iss.Code == "structural_diagnostics_incomplete" && iss.Verdict == dcverify.EvidenceVerdictIncomplete {
			foundIssue = true
		}
	}
	if !foundIssue {
		t.Fatalf("expected structural_diagnostics_incomplete issue in dc-evidence response, got %+v", evRes.Issues)
	}
}
