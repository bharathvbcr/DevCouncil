package verify

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcgrep"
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
{"db_path":"/tmp/codeintel.db","generation_id":4,"node_count":42,"edge_count":15,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":1,"expected_schema_version":1,"host_contract_version":4,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true},"coverage_gaps":{"partial_parse":["pkg/broken.go"]}}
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

// devmap affected takes up to 512 files and answers them all from one token
// budget, naming tests but not the files that call them. A task with more than
// 16 planned files must still be asked about in batches and keep the callers
// and callees that devmap neighbors adds, whether affected answers or not.
func TestCollectDevMapConeOfManyPlannedFilesIsNotNarrowed(t *testing.T) {
	const affectedAnswer = `{"targets":[],"tests":{"items":[],"resolution":"Available","shown":0,"total":9,"hidden":9,"truncated":true,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}`
	for _, tc := range []struct {
		name          string
		planned       int
		affected      string
		wantAffected  int
		wantNeighbors int
		wantOutside   []string
	}{
		{"one batch", 16, "echo '" + affectedAnswer + "'; exit 0", 1, 0, []string{"pkg/caller.go::Call"}},
		{"two batches", 20, "echo '" + affectedAnswer + "'; exit 0", 2, 2, nil},
		{"two batches refused", 20, "echo refused >&2; exit 1", 2, 2, nil},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			log := filepath.Join(root, "argv.log")
			// The caller is an edge of the last planned file, so only the last
			// batch names it. At depth 1 the same command answers what symbols
			// the changed file holds.
			bin := writeFakeDevMap(t, `
echo "$*" >> '`+log+`'
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/codeintel.db","generation_id":4,"node_count":42,"edge_count":15,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":1,"expected_schema_version":1,"host_contract_version":4,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}'
      exit 0
      ;;
    affected)
      `+tc.affected+`
      ;;
    neighbors)
      case " $* " in
        *" pkg/f19.go "*|*" --depth 1 "*)
          echo '{"neighbors":[{"target":"pkg/f19.go","callers":{"items":[{"source_file":"pkg/caller.go","source_symbol":"Call","target_file":"pkg/f19.go","target_symbol":"Do","edge_kind":"calls","confidence":1.0}],"hidden":0},"callees":{"items":[],"hidden":0}}]}'
          ;;
        *) echo '{"neighbors":[]}' ;;
      esac
      exit 0
      ;;
  esac
done
echo '{}'
`)
			var planned []dc.PlannedFile
			for i := range tc.planned {
				planned = append(planned, dc.PlannedFile{Path: fmt.Sprintf("pkg/f%02d.go", i), AllowedChange: dc.ChangeModify})
			}
			ev := CollectDevMapCone(context.Background(), devmap.New(bin, root), root, []string{"pkg/caller.go"}, planned, "")
			if ev == nil {
				t.Fatal("expected non-nil DevMapConeEvidence")
			}
			if !slices.Equal(ev.OutOfConeTouches, tc.wantOutside) {
				t.Errorf("OutOfConeTouches = %v, want %v", ev.OutOfConeTouches, tc.wantOutside)
			}
			// Either the affected answer was cut by its budget, or the
			// neighbors answer for the first batch named none of its files.
			if !ev.Truncated {
				t.Error("a cut answer must leave the cone marked truncated")
			}

			argv, err := os.ReadFile(log)
			if err != nil {
				t.Fatal(err)
			}
			calls := map[string]int{}
			asked := map[string]map[string]bool{"affected": {}, "neighbors": {}}
			for line := range strings.Lines(string(argv)) {
				options, targets, ok := strings.Cut(strings.TrimSpace(line), " -- ")
				if !ok || !strings.Contains(options, "--depth 2") {
					continue
				}
				kind := "neighbors"
				if strings.Contains(options, "affected") {
					kind = "affected"
				}
				calls[kind]++
				files := strings.Fields(targets)
				if len(files) > 16 {
					t.Errorf("%s was asked about %d files at once", kind, len(files))
				}
				for _, file := range files {
					asked[kind][file] = true
				}
			}
			if calls["affected"] != tc.wantAffected || calls["neighbors"] != tc.wantNeighbors {
				t.Errorf("calls = %v, want %d affected and %d neighbors", calls, tc.wantAffected, tc.wantNeighbors)
			}
			if len(asked["affected"]) != tc.planned {
				t.Errorf("affected was asked about %d of %d planned files", len(asked["affected"]), tc.planned)
			}
		})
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
      echo '{"db_path":"/tmp/codeintel.db","generation_id":2,"node_count":10,"edge_count":4,"pending_count":0,"quarantined_count":0,"is_fresh":false,"host_contract_version":4,"reader_ready":true,"query_ready":true,"capabilities":{}}'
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

func TestHasDevMapIndexDetectsSQLiteStoreAndLegacyFallbacks(t *testing.T) {
	t.Run("empty_repo_returns_false", func(t *testing.T) {
		t.Setenv("DEVMAP_HOME", "")
		if HasDevMapIndex(t.TempDir()) {
			t.Fatal("expected HasDevMapIndex=false for empty repo")
		}
	})

	t.Run("devmap_sqlite_in_dot_devmap", func(t *testing.T) {
		t.Setenv("DEVMAP_HOME", "")
		root := t.TempDir()
		storePath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(storePath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(storePath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if !HasDevMapIndex(root) {
			t.Fatalf("expected HasDevMapIndex=true when only %s exists", storePath)
		}
	})

	t.Run("devmap_sqlite_in_dot_devcouncil", func(t *testing.T) {
		t.Setenv("DEVMAP_HOME", "")
		root := t.TempDir()
		storePath := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(storePath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(storePath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if !HasDevMapIndex(root) {
			t.Fatalf("expected HasDevMapIndex=true when only %s exists", storePath)
		}
	})

	t.Run("devmap_sqlite_via_DEVMAP_HOME", func(t *testing.T) {
		home := filepath.Join(t.TempDir(), "custom-devmap-home")
		t.Setenv("DEVMAP_HOME", home)
		storePath := filepath.Join(home, "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(storePath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(storePath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if !HasDevMapIndex(t.TempDir()) {
			t.Fatalf("expected HasDevMapIndex=true when only DEVMAP_HOME store %s exists", storePath)
		}
	})

	for _, tc := range []struct {
		name    string
		relPath string
	}{
		{name: "legacy_code_graph_json", relPath: filepath.Join(".devmap", "graph", "code_graph.json")},
		{name: "legacy_repo_map_json", relPath: filepath.Join(".devmap", "repo_map.json")},
		{name: "legacy_codeintel_db", relPath: filepath.Join(".devmap", "codeintel.db")},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("DEVMAP_HOME", "")
			root := t.TempDir()
			p := filepath.Join(root, tc.relPath)
			if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(p, []byte("{}"), 0o600); err != nil {
				t.Fatal(err)
			}
			if !HasDevMapIndex(root) {
				t.Fatalf("expected HasDevMapIndex=true for legacy fallback %s", tc.relPath)
			}
		})
	}
}

func TestCollectDevMapConeClassifiesBlastCompletenessFailClosed(t *testing.T) {
	baseSHA := strings.Repeat("a", 40)
	headSHA := strings.Repeat("b", 40)
	change := baseSHA + ".." + headSHA

	cases := []struct {
		name           string
		blastJSON      string
		wantIncomplete bool
	}{
		{
			name:           "clean_complete_blast",
			blastJSON:      `{"change":"` + change + `","complete":true,"changed_files":[],"seeds":[{"file_path":"pkg/planned.go","qualified_name":"pkg/planned.go::Do","start_line":1,"end_line":5}],"impacted":[],"tests":[],"unavailable":[],"unattributed":[]}`,
			wantIncomplete: false,
		},
		{
			name:           "advisory_owners_unavailable_only",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[{"file_path":"pkg/planned.go","qualified_name":"pkg/planned.go::Do","start_line":1,"end_line":5}],"impacted":[],"tests":[],"unavailable":[{"kind":"owners_unavailable"}],"unattributed":[]}`,
			wantIncomplete: false,
		},
		{
			name:           "partial_coverage",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"partial_coverage"}],"unattributed":[]}`,
			wantIncomplete: true,
		},
		{
			name:           "result_truncated",
			blastJSON:      `{"change":"` + change + `","complete":true,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[],"unattributed":[],"truncated":true,"result_truncation":{"arrays":[{"pointer":"/seeds","kept":0,"total":9}],"arrays_total":1,"budget_bytes":10,"original_bytes":20}}`,
			wantIncomplete: true,
		},
		{
			name:           "file_renamed",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"change_unattributed"}],"unattributed":[{"path":"pkg/old.go","reason":{"kind":"file_renamed"}}]}`,
			wantIncomplete: true,
		},
		{
			name:           "file_deleted",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"change_unattributed"}],"unattributed":[{"path":"pkg/removed.go","reason":{"kind":"no_post_image_lines","status":"deleted"}}]}`,
			wantIncomplete: true,
		},
		{
			name:           "no_post_image_lines_other",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"change_unattributed"}],"unattributed":[{"path":"pkg/empty.go","reason":{"kind":"no_post_image_lines","status":"modified"}}]}`,
			wantIncomplete: true,
		},
		{
			name:           "unknown_unavailable_kind",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"future_unknown_unavailable"}],"unattributed":[]}`,
			wantIncomplete: true,
		},
		{
			name:           "unattributed_mismatch",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"change_unattributed"}],"unattributed":[]}`,
			wantIncomplete: true,
		},
		{
			name:           "unexplained_complete_false",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[],"unattributed":[]}`,
			wantIncomplete: true,
		},
		{
			name:           "impact_incomplete_cap_limit",
			blastJSON:      `{"change":"` + change + `","complete":false,"changed_files":[],"seeds":[],"impacted":[],"tests":[],"unavailable":[{"kind":"impact_incomplete","depth":2,"reached":500}],"unattributed":[]}`,
			wantIncomplete: true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			root := t.TempDir()
			bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      echo '{"db_path":"/tmp/devmap.sqlite","generation_id":4,"node_count":42,"edge_count":15,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":31,"expected_schema_version":31,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true,"blast":true}}'
      exit 0
      ;;
    affected)
      echo '{"targets":["pkg/planned.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}'
      exit 0
      ;;
    blast)
      printf '%s\n' '`+tc.blastJSON+`'
      exit 0
      ;;
  esac
done
echo '{}'
`)
			ev := CollectDevMapCone(
				context.Background(),
				devmap.New(bin, root),
				root,
				[]string{"pkg/planned.go"},
				[]dc.PlannedFile{{Path: "pkg/planned.go", AllowedChange: dc.ChangeModify}},
				baseSHA,
			)
			if ev == nil {
				t.Fatal("expected non-nil DevMapConeEvidence")
			}
			if ev.WalkIncomplete != tc.wantIncomplete {
				t.Fatalf("case %q: WalkIncomplete = %v, want %v (ev=%+v)", tc.name, ev.WalkIncomplete, tc.wantIncomplete, ev)
			}
			verdict := VerifyDevMapCone("T-BLAST-"+tc.name, *ev)
			if verdict.Strength != dcverify.StrengthDerived {
				t.Fatalf("Strength = %q, want %q", verdict.Strength, dcverify.StrengthDerived)
			}
		})
	}
}

type fakeConeGrepSearcher struct {
	matches []dcgrep.Match
}

func (f *fakeConeGrepSearcher) Search(_ context.Context, _ dcgrep.Request) (*dcgrep.Result, error) {
	return &dcgrep.Result{OK: true, Matches: f.matches}, nil
}

func TestHasDevMapIndexDetectsCanonicalSQLiteAndStackedDelta(t *testing.T) {
	t.Run("devmap_sqlite", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(devmap.DevmapHomeEnv, "")
		if HasDevMapIndex(root) {
			t.Fatal("expected HasDevMapIndex=false for empty repo")
		}
		dbPath := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if err := os.MkdirAll(filepath.Dir(dbPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(dbPath, []byte("sqlite"), 0o600); err != nil {
			t.Fatal(err)
		}
		if !HasDevMapIndex(root) {
			t.Fatal("expected HasDevMapIndex=true for .devmap/codeintel/devmap.sqlite")
		}
	})

	t.Run("stacked_delta_sqlite", func(t *testing.T) {
		root := t.TempDir()
		t.Setenv(devmap.DevmapHomeEnv, "")
		deltaPath := filepath.Join(root, ".devcouncil", "codeintel", "delta.sqlite")
		if err := os.MkdirAll(filepath.Dir(deltaPath), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(deltaPath, []byte("delta"), 0o600); err != nil {
			t.Fatal(err)
		}
		if !HasDevMapIndex(root) {
			t.Fatal("expected HasDevMapIndex=true for stacked .devcouncil/codeintel/delta.sqlite")
		}
	})
}

func TestCollectDevMapConeFailsClosedOnBlastCompletenessAndAttachesLexicalFallback(t *testing.T) {
	root := t.TempDir()
	bin := writeFakeDevMap(t, `
for arg in "$@"; do
  case "$arg" in
    status)
      cat <<'JSON'
{"db_path":"/tmp/devmap.sqlite","generation_id":8,"node_count":42,"edge_count":15,"pending_count":0,"quarantined_count":0,"is_fresh":true,"schema_version":1,"expected_schema_version":1,"host_contract_version":2,"reader_ready":true,"query_ready":true,"capabilities":{"affected":true}}
JSON
      exit 0
      ;;
    affected)
      cat <<'JSON'
{"targets":["pkg/planned.go"],"tests":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1},"blast_radius":{"layers":{"items":[],"resolution":"Available","shown":0,"total":0,"hidden":0,"truncated":false,"tokens_used":1}}}
JSON
      exit 0
      ;;
    blast)
      cat <<'JSON'
{"change":"1111111111111111111111111111111111111111..2222222222222222222222222222222222222222","complete":false,"changed_files":[{"path":"pkg/planned.go","status":{"kind":"modified"}}],"seeds":[{"file_path":"pkg/planned.go","qualified_name":"pkg/planned.go::VerifyToken","start_line":10,"end_line":20}],"impacted":[],"tests":[],"unattributed":[],"unavailable":[{"kind":"partial_coverage"}]}
JSON
      exit 0
      ;;
  esac
done
echo '{}'
`)

	grepFake := &fakeConeGrepSearcher{
		matches: []dcgrep.Match{
			{Path: ".env", LineNumber: 1, Line: "VerifyToken=secret"},
			{Path: "pkg/api/handler.go", LineNumber: 44, Line: "VerifyToken(req)"},
		},
	}

	ev := CollectDevMapConeWithGrep(
		context.Background(),
		devmap.New(bin, root),
		grepFake,
		root,
		[]string{"pkg/planned.go"},
		[]dc.PlannedFile{{Path: "pkg/planned.go", AllowedChange: dc.ChangeModify}},
		strings.Repeat("1", 40),
		devmap.LexicalFallbackOptions{MaxHits: 5},
	)
	if ev == nil {
		t.Fatal("expected non-nil DevMapConeEvidence")
	}
	if ev.CompletenessEnvelope.Complete {
		t.Fatalf("expected CompletenessEnvelope.Complete=false on partial_coverage, got %+v", ev.CompletenessEnvelope)
	}
	if !ev.CompletenessEnvelope.IsWalkIncomplete() || !ev.WalkIncomplete {
		t.Fatalf("expected WalkIncomplete=true on partial_coverage, got %+v", ev)
	}
	if len(ev.LexicalFallback) != 1 {
		t.Fatalf("expected 1 redacted lexical fallback hit, got %+v", ev.LexicalFallback)
	}
	if ev.LexicalFallback[0].FilePath != "pkg/api/handler.go" || ev.LexicalFallback[0].Strength != dcverify.StrengthDerived {
		t.Fatalf("unexpected lexical fallback hit: %+v", ev.LexicalFallback[0])
	}

	// Verify Run degrades and serializes canonical ObservationFacts.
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
	if status != "degraded" || passed {
		t.Fatalf("expected degraded verdict on partial_coverage, got status=%q passed=%v", status, passed)
	}
	facts := ObservationFacts(meta)
	if walkReason, ok := facts[devmap.FactCompletenessWalkIncomplete].(string); facts == nil || facts[devmap.FactCompletenessComplete] != false || !ok || walkReason == "" {
		t.Fatalf("unexpected ObservationFacts: %+v", facts)
	}
}
