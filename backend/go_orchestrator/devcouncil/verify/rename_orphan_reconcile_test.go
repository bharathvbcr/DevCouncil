package verify_test

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func assertNoDuplicateGapIDs(t *testing.T, gaps []verify.Gap) {
	t.Helper()
	seen := make(map[string]verify.Gap, len(gaps))
	for _, g := range gaps {
		if prev, dup := seen[g.ID]; dup {
			t.Fatalf("duplicate gap ID %s:\n  first:  %+v\n  second: %+v", g.ID, prev, g)
		}
		seen[g.ID] = g
	}
}

func hasGapForFile(gaps []verify.Gap, gapType, file string) bool {
	for _, g := range gaps {
		if g.GapType == gapType && g.File != nil && *g.File == file {
			return true
		}
	}
	return false
}

// syntheticDCVerify writes a small executable script that answers `dcverify`
// invocations with a valid JSON payload carrying the requested in_scope and
// orphans arrays.
func syntheticDCVerify(t *testing.T, inScope, orphans []string) *dcverify.Client {
	t.Helper()
	testsupport.RequireShellFakes(t)
	if inScope == nil {
		inScope = []string{}
	}
	if orphans == nil {
		orphans = []string{}
	}
	// Every field of the v2 check reply (dc/dcverify wire_gen.go wireResult):
	// the client refuses a reply without schema_version, and an absent
	// degradation list must not stand in for an empty one.
	payload := map[string]any{
		"ok":                       true,
		"schema_version":           dcverify.SchemaVersion,
		"files":                    len(inScope) + len(orphans),
		"in_scope":                 inScope,
		"orphans":                  orphans,
		"untouched_planned":        []string{},
		"findings":                 []any{},
		"coverage_unmeasured":      []string{},
		"coverage_gaps":            []any{},
		"coverage_skipped_by_type": []string{},
		"stub_ast_parsed_files":    0,
		"runner_hijack_checked":    true,
		"lean_tcb_checked":         false,
		"stub_ast_degraded":        []string{},
		"binary_scan_degraded":     []any{},
		"substance": map[string]any{
			"added_lines":       0,
			"substantive_lines": 0,
			"trivial":           0,
			"moved":             0,
			"repeated":          0,
			"generated":         0,
			"judged":            false,
			"low":               false,
			"files":             []any{},
		},
	}
	raw, err := json.Marshal(payload)
	if err != nil {
		t.Fatalf("marshal synthetic dcverify payload: %v", err)
	}
	bin := filepath.Join(t.TempDir(), "fake-dcverify")
	script := "#!/bin/sh\ncat >/dev/null\nprintf '%s\\n' '" + string(raw) + "'\n"
	// #nosec G306 -- test executable stand-in.
	if err := os.WriteFile(bin, []byte(script), 0o755); err != nil {
		t.Fatalf("write fake-dcverify: %v", err)
	}
	return dcverify.New(bin, t.TempDir())
}

func TestRenameBypassBlockedWithAndWithoutDCVerify(t *testing.T) {
	cases := []struct {
		name        string
		sourcePath  string
		destPath    string
		sourceBody  string
		planned     []dc.PlannedFile
		wantGapType []string
	}{
		{
			name:       "unplanned file renamed onto planned path",
			sourcePath: "src/secret_unplanned.go",
			destPath:   "src/planned.go",
			sourceBody: "package src\n\nfunc Important() int { return 42 }\n",
			planned: []dc.PlannedFile{
				{Path: "src/planned.go", AllowedChange: dc.ChangeCreate},
			},
			wantGapType: []string{"orphan_diff"},
		},
		{
			name:       "unplanned dependency manifest renamed onto planned path",
			sourcePath: "go.mod",
			destPath:   "src/planned.txt",
			sourceBody: "module example.com/demo\n\ngo 1.24\n",
			planned: []dc.PlannedFile{
				{Path: "src/planned.txt", AllowedChange: dc.ChangeCreate},
			},
			wantGapType: []string{"orphan_diff", "dependency_risk"},
		},
		{
			name:       "read_only planned file renamed onto editable planned path",
			sourcePath: "tests/oracle.go",
			destPath:   "src/planned.go",
			sourceBody: "package tests\n\nfunc Oracle() bool { return true }\n",
			planned: []dc.PlannedFile{
				{Path: "tests/oracle.go", AllowedChange: dc.ChangeReadOnly},
				{Path: "src/planned.go", AllowedChange: dc.ChangeCreate},
			},
			wantGapType: []string{"oracle_tampering"},
		},
	}

	for _, tc := range cases {
		for _, withVerifier := range []bool{false, true} {
			mode := "without_dcverify"
			if withVerifier {
				mode = "with_dcverify"
			}
			t.Run(tc.name+"/"+mode, func(t *testing.T) {
				root := gitRepo(t)
				writeFile(t, root, tc.sourcePath, tc.sourceBody)
				attackCommit(t, root, "seed "+tc.sourcePath)

				// Rename via git mv so both worktree and index see a 100% rename.
				if err := os.MkdirAll(filepath.Join(root, filepath.Dir(tc.destPath)), 0o755); err != nil {
					t.Fatal(err)
				}
				runGitIn(t, root, "mv", tc.sourcePath, tc.destPath)

				state, err := verify.CollectGitStateReport(context.Background(), root)
				if err != nil {
					t.Fatalf("CollectGitStateReport: %v", err)
				}

				in := verify.Input{
					Root:         root,
					Task:         &store.Task{ID: "TASK-RENAME", Difficulty: "easy", PlannedFiles: tc.planned},
					GateMode:     "enforce",
					AllowNoRigor: !withVerifier,
				}
				if withVerifier {
					in.Rigor = dcverify.New(testsupport.DCVerify(t), root)
				}
				in.WithGitState(state)

				gaps, meta := verify.Run(context.Background(), in)
				assertNoDuplicateGapIDs(t, gaps)
				result := verify.ToMCP("TASK-RENAME", gaps, meta)
				if result.Passed || result.Status != "blocked" {
					t.Fatalf("rename bypass was not blocked: status=%s passed=%v gaps=%+v", result.Status, result.Passed, gaps)
				}
				for _, wantType := range tc.wantGapType {
					if !hasGapForFile(gaps, wantType, tc.sourcePath) {
						t.Errorf("missing %s gap for renamed source %q; got gaps=%+v", wantType, tc.sourcePath, gaps)
					}
				}
			})
		}
	}
}

func TestDCVerifyOrphanReconciliation(t *testing.T) {
	const minimalDiff = `diff --git a/src/planned.go b/src/planned.go
--- a/src/planned.go
+++ b/src/planned.go
@@ -1 +1 @@
-package src
+package src // edited
`

	t.Run("unseen orphan, dependency manifest, and read_only file produce Go gaps without duplicating seen paths", func(t *testing.T) {
		planned := []dc.PlannedFile{
			{Path: "src/planned.go", AllowedChange: dc.ChangeModify},
			{Path: "tests/oracle.go", AllowedChange: dc.ChangeReadOnly},
		}
		client := syntheticDCVerify(t,
			[]string{"src/planned.go"},
			[]string{
				"src/already_orphan.go", // already in ChangedFiles (with ./ prefix)
				"pkg/win_orphan.go",     // already in ChangedFiles (with backslash)
				"src/hidden_orphan.go",  // unseen by Go
				"go.mod",                // unseen dependency manifest
				"tests/oracle.go",       // unseen read_only planned file
			},
		)
		in := verify.Input{
			Task:         &store.Task{ID: "TASK-RECON", Difficulty: "easy", PlannedFiles: planned},
			GateMode:     "enforce",
			ChangedFiles: []string{"src/planned.go", "./src/already_orphan.go", `pkg\win_orphan.go`},
			DiffContent:  minimalDiff,
			DiffEmpty:    false,
			WorkPresent:  true,
			Rigor:        client,
		}

		gaps, meta := verify.Run(context.Background(), in)
		assertNoDuplicateGapIDs(t, gaps)
		result := verify.ToMCP("TASK-RECON", gaps, meta)
		if result.Passed || result.Status != "blocked" {
			t.Fatalf("expected blocked verdict, got status=%s passed=%v", result.Status, result.Passed)
		}

		// Seen orphans emitted once (from Go's ChangedFiles, not duplicated by reconciliation).
		if !hasGapForFile(gaps, "orphan_diff", "./src/already_orphan.go") {
			t.Errorf("expected orphan_diff for ./src/already_orphan.go; gaps=%+v", gaps)
		}
		if hasGapForFile(gaps, "orphan_diff", "src/already_orphan.go") {
			t.Errorf("reconciliation duplicated normalized already_orphan.go; gaps=%+v", gaps)
		}
		if !hasGapForFile(gaps, "orphan_diff", `pkg\win_orphan.go`) {
			t.Errorf("expected orphan_diff for pkg\\win_orphan.go; gaps=%+v", gaps)
		}
		if hasGapForFile(gaps, "orphan_diff", "pkg/win_orphan.go") {
			t.Errorf("reconciliation duplicated backslash win_orphan.go; gaps=%+v", gaps)
		}

		// Unseen paths routed through Go's ScopeJudge + detectors.
		if !hasGapForFile(gaps, "orphan_diff", "src/hidden_orphan.go") {
			t.Errorf("expected orphan_diff for unseen src/hidden_orphan.go; gaps=%+v", gaps)
		}
		if !hasGapForFile(gaps, "orphan_diff", "go.mod") {
			t.Errorf("expected orphan_diff for unseen go.mod; gaps=%+v", gaps)
		}
		if !hasGapForFile(gaps, "dependency_risk", "go.mod") {
			t.Errorf("expected dependency_risk for unseen go.mod; gaps=%+v", gaps)
		}
		if !hasGapForFile(gaps, "oracle_tampering", "tests/oracle.go") {
			t.Errorf("expected oracle_tampering for unseen read_only tests/oracle.go; gaps=%+v", gaps)
		}
		if hasGapForFile(gaps, "orphan_diff", "tests/oracle.go") {
			t.Errorf("read_only tests/oracle.go should emit oracle_tampering, not orphan_diff; gaps=%+v", gaps)
		}
	})

	t.Run("tool state, editable ScopeJudge matches, and submodule children emit no false positives", func(t *testing.T) {
		planned := []dc.PlannedFile{
			{Path: "src/*.go", AllowedChange: dc.ChangeModify},
			{Path: "vendor/sub", AllowedChange: dc.ChangeModify},
		}
		client := syntheticDCVerify(t,
			[]string{"src/planned.go"},
			[]string{
				".devcouncil/state.json",
				".devmap/graph.db",
				"./src/also_planned.go",
				"vendor/sub/inner.go",
			},
		)
		in := verify.Input{
			Task:         &store.Task{ID: "TASK-NOFP", Difficulty: "easy", PlannedFiles: planned},
			GateMode:     "enforce",
			ChangedFiles: []string{"src/planned.go", "vendor/sub"},
			DiffContent:  minimalDiff,
			DiffEmpty:    false,
			WorkPresent:  true,
			Rigor:        client,
			// A code change with no command and no acceptance criterion is
			// degraded, never verified (#175); one passing check supplies the
			// evidence so the verdict reflects scope alone.
			Commands:   []string{"required-check"},
			RunCommand: func(string) verify.CommandOutcome { return verify.CommandOutcome{} },
		}

		gaps, meta := verify.Run(context.Background(), in)
		assertNoDuplicateGapIDs(t, gaps)
		result := verify.ToMCP("TASK-NOFP", gaps, meta)
		if !result.Passed || result.Status != "verified" {
			t.Fatalf("expected clean verified verdict with no false positives, got status=%s passed=%v gaps=%+v",
				result.Status, result.Passed, gaps)
		}
	})
}
