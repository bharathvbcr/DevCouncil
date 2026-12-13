package verify

import (
	"context"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
)

func writeFakeDevMap(t *testing.T, script string) string {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("POSIX shell fake devmap helper")
	}
	dir := t.TempDir()
	bin := filepath.Join(dir, "devmap")
	full := "#!/bin/sh\n" + script + "\n"
	if err := os.WriteFile(bin, []byte(full), 0o755); err != nil {
		t.Fatal(err)
	}
	return bin
}

func TestCollectDevMapConeDetectsOutOfConeAndCompletenessSignals(t *testing.T) {
	root := t.TempDir()
	// The fake status advertises host contract 2, the version devmap.Advanced
	// requires on this branch; contract 1 is refused and the walk would fall
	// back to Neighbors instead of exercising the affected-cone path.
	bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      cat <<'JSON'
{"db_path":"/tmp/codeintel.db","generation_id":4,"node_count":42,"edge_count":15,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":1,"expected_schema_version":1,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true},"coverage_gaps":{"partial_parse":["pkg/broken.go"]}}
JSON
      exit 0
      ;;
    affected)
      cat <<'JSON'
{"targets":["pkg/planned.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[{"file_path":"pkg/incone.go","qualified_name":"pkg/incone.go::Helper"}],"resolution":"Available","shown":1,"total":2,"hidden":1,"truncated":true,"tokens_used":10,"walk_incomplete":"depth cap reached"}}}
JSON
      exit 0
      ;;
    neighbors)
      cat <<'JSON'
{"neighbors":[{"target":"pkg/outofcone.go","callers":{"items":[{"source_file":"pkg/outofcone.go","source_symbol":"AdminBypass","target_file":"pkg/other.go","target_symbol":"Do","edge_kind":"calls","confidence":1.0}],"hidden":0},"callees":{"items":[],"hidden":0}}]}
JSON
      exit 0
      ;;
  esac
done
echo '{}'
`)

	dm := devmap.New(bin, root)
	ev := CollectDevMapCone(
		context.Background(),
		dm,
		root,
		[]string{"pkg/planned.go", "pkg/incone.go", "pkg/outofcone.go"},
		[]dc.PlannedFile{{Path: "pkg/planned.go", AllowedChange: dc.ChangeModify}},
		"",
	)
	if ev == nil {
		t.Fatal("expected non-nil DevMapConeEvidence")
	}
	if !ev.WalkIncomplete {
		t.Fatalf("expected WalkIncomplete=true, got %+v", ev)
	}
	if !ev.Truncated {
		t.Fatalf("expected Truncated=true, got %+v", ev)
	}
	if len(ev.PartialParseFiles) != 1 || ev.PartialParseFiles[0] != "pkg/broken.go" {
		t.Fatalf("PartialParseFiles = %v, want [pkg/broken.go]", ev.PartialParseFiles)
	}
	if len(ev.OutOfConeTouches) != 1 || ev.OutOfConeTouches[0] != "pkg/outofcone.go::AdminBypass" {
		t.Fatalf("OutOfConeTouches = %v, want [pkg/outofcone.go::AdminBypass]", ev.OutOfConeTouches)
	}

	// VerifyDevMapCone emits StrengthDerived, advisory architecture_drift gap,
	// and three DegradedReasons (walk_incomplete, truncated, partial_parse).
	verdict := VerifyDevMapCone("T-CONE-1", *ev)
	if verdict.Strength != dcverify.StrengthDerived {
		t.Fatalf("Strength = %q, want %q", verdict.Strength, dcverify.StrengthDerived)
	}
	if len(verdict.DegradedReasons) != 3 {
		t.Fatalf("DegradedReasons = %v, want 3 reasons", verdict.DegradedReasons)
	}
	if len(verdict.Gaps) != 1 || verdict.Gaps[0].GapType != "architecture_drift" || verdict.Gaps[0].Blocking {
		t.Fatalf("Gaps = %+v, want 1 non-blocking architecture_drift gap", verdict.Gaps)
	}

	// Running verify.Run with this evidence must degrade (never verified).
	gaps, meta := Run(context.Background(), Input{
		Root:         root,
		Task:         &storeTaskForConeTest,
		GateMode:     "enforce",
		ChangedFiles: []string{"pkg/planned.go"},
		WorkPresent:  true,
		AllowNoRigor: true,
		DevMapCone:   ev,
		RunCommand:   func(string) CommandOutcome { return CommandOutcome{ExitCode: 0, OutputCaptured: true} },
	})
	status, passed, reasons := Verdict(gaps, meta)
	if status != "degraded" || passed || len(reasons) < 3 {
		t.Fatalf("Verdict = (%q, %v, %v), want degraded with >=3 reasons", status, passed, reasons)
	}
}

func TestCollectDevMapConeFailsClosedOnMissingBinaryOrStaleIndex(t *testing.T) {
	// 1. Index exists on disk, but devmap client is nil -> fails closed.
	root := t.TempDir()
	graphDir := filepath.Join(root, ".devmap", "graph")
	if err := os.MkdirAll(graphDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(graphDir, "code_graph.json"), []byte(`{"nodes":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	evMissing := CollectDevMapCone(context.Background(), nil, root, []string{"pkg/a.go"}, nil, "")
	if evMissing == nil || !evMissing.WalkIncomplete {
		t.Fatalf("missing binary with index present = %+v, want WalkIncomplete=true", evMissing)
	}

	// 2. Stale index (is_fresh=false) -> fails closed.
	bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/codeintel.db","generation_id":2,"node_count":10,"edge_count":4,"pending_count":0,"quarantined_count":0,"is_fresh":false,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{}}'
      exit 0
      ;;
  esac
done
exit 1
`)
	evStale := CollectDevMapCone(context.Background(), devmap.New(bin, root), root, []string{"pkg/a.go"}, nil, "")
	if evStale == nil || !evStale.WalkIncomplete {
		t.Fatalf("stale index = %+v, want WalkIncomplete=true", evStale)
	}
}

func TestRunRangeEvaluatesDevMapConeDriftAndDegradesOnIncomplete(t *testing.T) {
	root := t.TempDir()
	res := RunRange(context.Background(), RangeInput{
		Root:     root,
		BaseSHA:  strings.Repeat("1", 40),
		HeadSHA:  strings.Repeat("2", 40),
		GateMode: "enforce",
		State: RangeState{
			Changed: []string{"app.go"},
			Diff:    "diff --git a/app.go b/app.go\n+func A() {}\n",
		},
		Rigor: fakeDCVerify(t, cleanDCVerifyJSON),
		DevMapCone: &DevMapConeEvidence{
			WalkIncomplete:   true,
			OutOfConeTouches: []string{"pkg/admin.go::ResetAll"},
		},
	})
	if res.Status != "degraded" || res.Passed {
		t.Fatalf("RunRange status=%q passed=%v, want degraded/false (rigorErr=%v code=%q detail=%q)",
			res.Status, res.Passed, res.RigorError, res.RigorErrorCode, res.RigorErrorDetail)
	}
	foundDrift := false
	for _, g := range res.Gaps {
		if g.GapType == "architecture_drift" && !g.Blocking {
			foundDrift = true
		}
	}
	if !foundDrift {
		t.Fatalf("expected non-blocking architecture_drift gap in RunRange, got %+v", res.Gaps)
	}
	foundDegraded := false
	for _, d := range res.Degraded {
		if d.Code == DegradedDevMapConeIncomplete {
			foundDegraded = true
		}
	}
	if !foundDegraded {
		t.Fatalf("expected %s in RangeResult.Degraded, got %+v", DegradedDevMapConeIncomplete, res.Degraded)
	}
}

var storeTaskForConeTest = store.Task{
	ID: "T-CONE-1",
	PlannedFiles: []dc.PlannedFile{
		{Path: "pkg/planned.go", AllowedChange: dc.ChangeModify},
	},
}
