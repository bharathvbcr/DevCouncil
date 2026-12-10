//go:build windows

package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func makeJunction(t *testing.T, link, target string) {
	t.Helper()
	out, err := exec.CommandContext(t.Context(), "cmd", "/c", "mklink", "/J", link, target).CombinedOutput()
	if err != nil {
		t.Skipf("creating a Windows directory junction failed: %v: %s", err, out)
	}
}

func TestNormalizeRepoPathRejectsWindowsDirectoryJunctions(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	internal := filepath.Join(root, "internal")
	for _, d := range []string{filepath.Join(root, "sub"), internal, outside} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	for _, f := range []string{
		filepath.Join(outside, "secret.txt"),
		filepath.Join(internal, "inside.txt"),
		filepath.Join(root, "sub", "plain.txt"),
	} {
		if err := os.WriteFile(f, []byte("data"), 0o644); err != nil {
			t.Fatal(err)
		}
	}

	extJunction := filepath.Join(root, "ext_j")
	intJunction := filepath.Join(root, "sub", "int_j")
	makeJunction(t, extJunction, outside)
	makeJunction(t, intJunction, internal)

	rejected := []string{
		"ext_j",
		"ext_j/secret.txt",
		"ext_j/new_file.txt",
		"sub/int_j",
		"sub/int_j/inside.txt",
		"sub/int_j/nested/missing.txt",
		filepath.Join(extJunction, "secret.txt"),
		filepath.Join(intJunction, "inside.txt"),
	}
	for _, raw := range rejected {
		normalized, outsideRoot := NormalizeRepoPath(root, raw)
		if !outsideRoot {
			t.Errorf("NormalizeRepoPath(root, %q) = (%q, false), want outside=true for path traversing a Windows junction", raw, normalized)
		}
	}

	// Ordinary paths inside the repo remain contained.
	if normalized, outsideRoot := NormalizeRepoPath(root, "sub/plain.txt"); outsideRoot || normalized != "sub/plain.txt" {
		t.Errorf("NormalizeRepoPath(root, %q) = (%q, %v), want (%q, false)", "sub/plain.txt", normalized, outsideRoot, "sub/plain.txt")
	}

	// FileGate write and read checks refuse junction paths with RuleOutsideRoot
	// and a reason explaining that reparse points/junctions are refused.
	task := &dc.Task{
		ID:           "TASK-JUNCTION",
		PlannedFiles: []dc.PlannedFile{{Path: "ext_j/secret.txt", AllowedChange: dc.ChangeModify}},
	}
	gate := FileGate{Root: root, HardRules: true}

	writeDecision := gate.EvaluateFileChange("ext_j/secret.txt", task, dc.OpWrite, false)
	if !writeDecision.Blocked() || writeDecision.Rule != RuleOutsideRoot {
		t.Fatalf("EvaluateFileChange through junction = %+v, want blocked with %q", writeDecision, RuleOutsideRoot)
	}
	if !strings.Contains(strings.ToLower(writeDecision.Reason), "reparse") {
		t.Errorf("EvaluateFileChange reason = %q, want explanation mentioning reparse points/junctions", writeDecision.Reason)
	}

	readDecision := gate.EvaluateRead("sub/int_j/inside.txt", task)
	if !readDecision.Blocked() || readDecision.Rule != RuleOutsideRoot {
		t.Fatalf("EvaluateRead through internal junction = %+v, want blocked with %q", readDecision, RuleOutsideRoot)
	}
	if !strings.Contains(strings.ToLower(readDecision.Reason), "reparse") {
		t.Errorf("EvaluateRead reason = %q, want explanation mentioning reparse points/junctions", readDecision.Reason)
	}
}
