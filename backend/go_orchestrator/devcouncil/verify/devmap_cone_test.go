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
    arch-check)
      cat <<'JSON'
{"available":true,"generation_id":4,"min_confidence":0.5,"subsystems_analyzed":2,"cross_subsystem_edges_total":1,"cross_subsystem_pairs":1,"subsystem_cycles":[],"subsystem_cycles_total":0,"boundary_violations":[],"boundary_violations_total":0,"budget_exceeded":false,"passed":true}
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
	// 1. Nil devmap client fails closed unconditionally without probing disk artifacts.
	root := t.TempDir()
	evMissing := CollectDevMapCone(context.Background(), nil, root, []string{"pkg/a.go"}, nil, "")
	if evMissing == nil || !evMissing.WalkIncomplete {
		t.Fatalf("missing binary = %+v, want WalkIncomplete=true", evMissing)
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

func TestCollectAndVerifyDevMapConeBlocksBoundaryViolationsAndStrictCone(t *testing.T) {
	root := t.TempDir()
	bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/codeintel.db","generation_id":5,"node_count":20,"edge_count":8,"pending_count":0,"quarantined_count":0,"is_fresh":true,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'
      exit 0
      ;;
    affected)
      echo '{"targets":["pkg/planned.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'
      exit 0
      ;;
    neighbors)
      echo '{"neighbors":[{"target":"pkg/outofcone.go","callers":{"items":[{"source_file":"pkg/outofcone.go","source_symbol":"Rogue","target_file":"pkg/other.go","target_symbol":"Do","edge_kind":"calls","confidence":1.0}],"hidden":0},"callees":{"items":[],"hidden":0}}]}'
      exit 0
      ;;
    arch-check)
      cat <<'JSON'
{
  "available": true,
  "generation_id": 5,
  "min_confidence": 0.5,
  "subsystems_analyzed": 2,
  "cross_subsystem_edges_total": 1,
  "cross_subsystem_pairs": 1,
  "subsystem_cycles": [],
  "subsystem_cycles_total": 1,
  "boundary_violations": [
    {
      "rule_from": "policy/*",
      "rule_to": "storage/*",
      "action": "deny",
      "reason": "policy must not depend on storage",
      "edge": {
        "source_subsystem": "policy/core",
        "target_subsystem": "storage/db",
        "source_file": "policy/core/gate.go",
        "target_file": "storage/db/conn.go",
        "source_symbol": "Check",
        "target_symbol": "Open",
        "edge_kind": "calls",
        "confidence_millis": 1000
      }
    }
  ],
  "boundary_violations_total": 1,
  "budget_exceeded": true,
  "passed": false
}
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
		[]string{"pkg/planned.go", "pkg/outofcone.go"},
		[]dc.PlannedFile{{Path: "pkg/planned.go", AllowedChange: dc.ChangeModify}},
		"",
	)
	if ev == nil || ev.ArchCheck == nil {
		t.Fatalf("expected ArchCheck to be collected, got %+v", ev)
	}
	ev.EnforceBoundaries = true
	ev.EnforceCone = true

	verdict := VerifyDevMapCone("T-BOUNDARY-1", *ev)
	if len(verdict.DegradedReasons) != 0 {
		t.Fatalf("unexpected DegradedReasons: %v", verdict.DegradedReasons)
	}
	foundBoundary := false
	foundCycle := false
	foundStrictCone := false
	for _, g := range verdict.Gaps {
		if g.GapType == "architecture_boundary_violation" && g.Blocking {
			foundBoundary = true
		}
		if g.GapType == "architecture_cycle_budget" && g.Blocking {
			foundCycle = true
		}
		if g.GapType == "architecture_drift" && g.Blocking {
			foundStrictCone = true
		}
	}
	if !foundBoundary || !foundCycle || !foundStrictCone {
		t.Fatalf("expected blocking boundary, cycle, and cone gaps, got %+v", verdict.Gaps)
	}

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
	status, passed, _ := Verdict(gaps, meta)
	if status != "blocked" || passed {
		t.Fatalf("Verdict = (%q, %v), want (blocked, false)", status, passed)
	}
}
