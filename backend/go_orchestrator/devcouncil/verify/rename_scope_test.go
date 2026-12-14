package verify

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
)

func initRenameTestRepo(t *testing.T, files map[string]string) string {
	t.Helper()
	root := t.TempDir()
	runGit := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", root, "-c", "user.name=t", "-c", "user.email=t@t"}, args...)...)
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	runGit("init", "-q")
	for rel, content := range files {
		full := filepath.Join(root, rel)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	runGit("add", ".")
	runGit("commit", "-q", "-m", "seed")
	return root
}

func runRenameTestGit(t *testing.T, root string, args ...string) {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", root, "-c", "user.name=t", "-c", "user.email=t@t"}, args...)...)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
}

func TestParseNameStatusRenamesAndCopies(t *testing.T) {
	t.Run("rename emits deleted source and destination", func(t *testing.T) {
		raw := []byte("R100\x00src/auth.go\x00docs/notes.txt\x00")
		got, err := parseNameStatus(raw)
		if err != nil {
			t.Fatalf("parseNameStatus: %v", err)
		}
		want := []nameStatus{
			{path: "src/auth.go", deleted: true},
			{path: "docs/notes.txt"},
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("got %+v, want %+v", got, want)
		}
	})

	t.Run("partial similarity rename emits deleted source and destination", func(t *testing.T) {
		raw := []byte("R085\x00pkg/old.go\x00pkg/new.go\x00")
		got, err := parseNameStatus(raw)
		if err != nil {
			t.Fatalf("parseNameStatus: %v", err)
		}
		want := []nameStatus{
			{path: "pkg/old.go", deleted: true},
			{path: "pkg/new.go"},
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("got %+v, want %+v", got, want)
		}
	})

	t.Run("copy emits only destination marked added", func(t *testing.T) {
		raw := []byte("C100\x00src/template.go\x00src/copied.go\x00")
		got, err := parseNameStatus(raw)
		if err != nil {
			t.Fatalf("parseNameStatus: %v", err)
		}
		want := []nameStatus{
			{path: "src/copied.go", added: true},
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("got %+v, want %+v", got, want)
		}
	})

	t.Run("mixed listing preserves all entries", func(t *testing.T) {
		raw := []byte("M\x00a.go\x00R100\x00b.go\x00c.go\x00C090\x00d.go\x00e.go\x00A\x00f.go\x00D\x00g.go\x00")
		got, err := parseNameStatus(raw)
		if err != nil {
			t.Fatalf("parseNameStatus: %v", err)
		}
		want := []nameStatus{
			{path: "a.go"},
			{path: "b.go", deleted: true},
			{path: "c.go"},
			{path: "e.go", added: true},
			{path: "f.go", added: true},
			{path: "g.go", deleted: true},
		}
		if !reflect.DeepEqual(got, want) {
			t.Fatalf("got %+v, want %+v", got, want)
		}
	})

	t.Run("error on empty or truncated rename and copy paths", func(t *testing.T) {
		bad := map[string][]byte{
			"rename empty source":      []byte("R100\x00\x00docs/notes.txt\x00"),
			"rename empty destination": []byte("R100\x00src/auth.go\x00\x00"),
			"rename truncated":         []byte("R100\x00src/auth.go\x00"),
			"copy empty source":        []byte("C100\x00\x00src/copied.go\x00"),
			"copy empty destination":   []byte("C100\x00src/template.go\x00\x00"),
			"copy truncated":           []byte("C100\x00src/template.go\x00"),
		}
		for name, raw := range bad {
			t.Run(name, func(t *testing.T) {
				if got, err := parseNameStatus(raw); err == nil {
					t.Fatalf("expected error for %s, got %+v", name, got)
				}
			})
		}
	})
}

func TestCollectGitStateReportIncludesRenameSourceAndDestination(t *testing.T) {
	root := initRenameTestRepo(t, map[string]string{
		"src/auth.go": "package auth\n\nfunc Check() bool { return true }\n",
	})
	if err := os.MkdirAll(filepath.Join(root, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	runRenameTestGit(t, root, "mv", "src/auth.go", "docs/notes.txt")

	state, err := CollectGitStateReport(context.Background(), root)
	if err != nil {
		t.Fatalf("CollectGitStateReport: %v", err)
	}
	if !slices.Contains(state.Changed, "src/auth.go") {
		t.Fatalf("expected src/auth.go in state.Changed, got %v", state.Changed)
	}
	if !slices.Contains(state.Changed, "docs/notes.txt") {
		t.Fatalf("expected docs/notes.txt in state.Changed, got %v", state.Changed)
	}
}

func TestCollectGitStateReportRenameAndRecreateSource(t *testing.T) {
	root := initRenameTestRepo(t, map[string]string{
		"src/auth.go": "package auth\n\nfunc Check() bool { return true }\n",
	})
	if err := os.MkdirAll(filepath.Join(root, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	runRenameTestGit(t, root, "mv", "src/auth.go", "docs/notes.txt")
	// Recreate the moved source path with new bytes on disk.
	const recreatedMarker = "RECREATED_MARKER_BYTES"
	if err := os.WriteFile(filepath.Join(root, "src/auth.go"), []byte("package auth\n// "+recreatedMarker+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	state, err := CollectGitStateReport(context.Background(), root)
	if err != nil {
		t.Fatalf("CollectGitStateReport: %v", err)
	}
	if !slices.Contains(state.Changed, "src/auth.go") || !slices.Contains(state.Changed, "docs/notes.txt") {
		t.Fatalf("expected both src/auth.go and docs/notes.txt in state.Changed, got %v", state.Changed)
	}
	if !strings.Contains(state.Diff, recreatedMarker) {
		t.Fatalf("expected recreated file bytes in state.Diff, got:\n%s", state.Diff)
	}
}

func TestVerifyRunBlocksUnplannedFileRename(t *testing.T) {
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	root := initRenameTestRepo(t, map[string]string{
		"src/auth.go": "package auth\n\nfunc Check() bool { return true }\n",
	})
	if err := os.MkdirAll(filepath.Join(root, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	runRenameTestGit(t, root, "mv", "src/auth.go", "docs/notes.txt")

	state, err := CollectGitStateReport(context.Background(), root)
	if err != nil {
		t.Fatalf("CollectGitStateReport: %v", err)
	}
	var in Input
	in.Task = &store.Task{
		ID:           "TASK-RENAME-ORPHAN",
		PlannedFiles: []dc.PlannedFile{{Path: "docs/notes.txt", AllowedChange: dc.ChangeCreate}},
	}
	in.Root = root
	in.GateMode = "enforce"
	in.AllowNoRigor = true
	in.WithGitState(state)

	gaps, meta := Run(context.Background(), in)
	res := ToMCP("TASK-RENAME-ORPHAN", gaps, meta)
	if res.Passed {
		t.Fatalf("expected enforce verification to fail on unplanned file rename, got passed=true (gaps=%+v)", gaps)
	}
	if res.Status == "verified" {
		t.Fatalf("expected non-verified status, got %q", res.Status)
	}
	wantID := StableGapID("TASK-RENAME-ORPHAN", "ORPHAN-src/auth.go")
	found := false
	for _, g := range res.BlockingGaps {
		if g.GapType == "orphan_diff" && g.File != nil && *g.File == "src/auth.go" && g.Blocking && g.ID == wantID {
			found = true
		}
	}
	if !found {
		t.Fatalf("expected blocking orphan_diff gap for src/auth.go (id=%s), got blocking=%+v", wantID, res.BlockingGaps)
	}
}

func TestVerifyRunBlocksUnplannedDependencyManifestRename(t *testing.T) {
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	root := initRenameTestRepo(t, map[string]string{
		"package.json": "{\"name\":\"demo\",\"version\":\"1.0.0\"}\n",
	})
	if err := os.MkdirAll(filepath.Join(root, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	runRenameTestGit(t, root, "mv", "package.json", "docs/notes.txt")

	state, err := CollectGitStateReport(context.Background(), root)
	if err != nil {
		t.Fatalf("CollectGitStateReport: %v", err)
	}
	var in Input
	in.Task = &store.Task{
		ID:           "TASK-RENAME-DEP",
		PlannedFiles: []dc.PlannedFile{{Path: "docs/notes.txt", AllowedChange: dc.ChangeCreate}},
	}
	in.Root = root
	in.GateMode = "enforce"
	in.AllowNoRigor = true
	in.WithGitState(state)

	gaps, meta := Run(context.Background(), in)
	res := ToMCP("TASK-RENAME-DEP", gaps, meta)
	if res.Passed {
		t.Fatalf("expected enforce verification to fail on dependency manifest rename, got passed=true")
	}
	if res.Status == "verified" {
		t.Fatalf("expected non-verified status, got %q", res.Status)
	}
	var sawOrphan, sawDep bool
	for _, g := range res.BlockingGaps {
		if g.File == nil || *g.File != "package.json" || !g.Blocking {
			continue
		}
		if g.GapType == "orphan_diff" && g.ID == StableGapID("TASK-RENAME-DEP", "ORPHAN-package.json") {
			sawOrphan = true
		}
		if g.GapType == "dependency_risk" && g.ID == StableGapID("TASK-RENAME-DEP", "DEP-package.json") {
			sawDep = true
		}
	}
	if !sawOrphan || !sawDep {
		t.Fatalf("expected blocking orphan_diff (%v) and dependency_risk (%v) for package.json, got %+v",
			sawOrphan, sawDep, res.BlockingGaps)
	}
}

func TestVerifyRunBlocksReadOnlyFileRename(t *testing.T) {
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	root := initRenameTestRepo(t, map[string]string{
		"contracts/schema.json": "{\"version\":1}\n",
	})
	if err := os.MkdirAll(filepath.Join(root, "docs"), 0o755); err != nil {
		t.Fatal(err)
	}
	runRenameTestGit(t, root, "mv", "contracts/schema.json", "docs/notes.txt")

	state, err := CollectGitStateReport(context.Background(), root)
	if err != nil {
		t.Fatalf("CollectGitStateReport: %v", err)
	}
	var in Input
	in.Task = &store.Task{
		ID: "TASK-RENAME-READONLY",
		PlannedFiles: []dc.PlannedFile{
			{Path: "contracts/schema.json", AllowedChange: dc.ChangeReadOnly},
			{Path: "docs/notes.txt", AllowedChange: dc.ChangeCreate},
		},
	}
	in.Root = root
	in.GateMode = "enforce"
	in.AllowNoRigor = true
	// OraclePaths intentionally left empty to verify Go scope detection alone catches read_only renames.
	in.WithGitState(state)

	gaps, meta := Run(context.Background(), in)
	res := ToMCP("TASK-RENAME-READONLY", gaps, meta)
	if res.Passed {
		t.Fatalf("expected enforce verification to fail on read_only file rename, got passed=true")
	}
	if res.Status == "verified" {
		t.Fatalf("expected non-verified status, got %q", res.Status)
	}
	wantID := StableGapID("TASK-RENAME-READONLY", "READONLY-contracts/schema.json")
	found := false
	for _, g := range res.BlockingGaps {
		if g.GapType == "oracle_tampering" && g.File != nil && *g.File == "contracts/schema.json" && g.Blocking && g.ID == wantID {
			found = true
		}
	}
	if !found {
		t.Fatalf("expected blocking oracle_tampering gap for contracts/schema.json (id=%s), got %+v", wantID, res.BlockingGaps)
	}
}

func TestVerifyRunAllowsPlannedToPlannedRename(t *testing.T) {
	t.Setenv("DEVCOUNCIL_ALLOW_NO_DCVERIFY", "1")
	root := initRenameTestRepo(t, map[string]string{
		"src/old.go": "package src\n\nfunc Value() int { return 42 }\n",
	})
	runRenameTestGit(t, root, "mv", "src/old.go", "src/new.go")

	state, err := CollectGitStateReport(context.Background(), root)
	if err != nil {
		t.Fatalf("CollectGitStateReport: %v", err)
	}
	var in Input
	in.Task = &store.Task{
		ID: "TASK-RENAME-PLANNED",
		PlannedFiles: []dc.PlannedFile{
			{Path: "src/old.go", AllowedChange: dc.ChangeDelete},
			{Path: "src/new.go", AllowedChange: dc.ChangeCreate},
		},
	}
	in.Root = root
	in.GateMode = "enforce"
	in.AllowNoRigor = true
	// A code change verified with no command and no acceptance criterion is
	// degraded, never passed (#175), so the rename is verified by one
	// passing check; this test is about scope, not about missing evidence.
	in.Commands = []string{"required-check"}
	in.RunCommand = func(string) CommandOutcome { return CommandOutcome{} }
	in.WithGitState(state)

	gaps, meta := Run(context.Background(), in)
	res := ToMCP("TASK-RENAME-PLANNED", gaps, meta)
	if !res.Passed {
		t.Fatalf("expected planned-to-planned rename to pass, got status=%q blocking=%+v", res.Status, res.BlockingGaps)
	}
	for _, g := range gaps {
		if g.GapType == "orphan_diff" || g.GapType == "dependency_risk" || g.GapType == "oracle_tampering" || g.GapType == "planned_file_not_changed" {
			t.Fatalf("unexpected scope gap on planned-to-planned rename: %+v", g)
		}
	}
}
