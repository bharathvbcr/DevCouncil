//go:build windows

package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func createTestJunction(t *testing.T, link, target string) {
	t.Helper()
	cmd := exec.Command("cmd", "/c", "mklink", "/J", link, target)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("mklink /J %s %s failed: %v\n%s", link, target, err, out)
	}
}

func TestNormalizeRepoPathWindowsJunctionOutsideRepo(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	for _, d := range []string{root, outside} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(outside, "id_rsa"), []byte("PRIVATE"), 0o600); err != nil {
		t.Fatal(err)
	}

	junc := filepath.Join(root, "escape")
	createTestJunction(t, junc, outside)

	for _, rel := range []string{"escape", "escape/id_rsa", "escape/newfile.txt"} {
		normalized, isOutside := NormalizeRepoPath(root, rel)
		if !isOutside {
			t.Errorf("NormalizeRepoPath(%q) reported contained as %q; junction points outside repo", rel, normalized)
		}
	}

	task := &dc.Task{
		ID:           "TASK-JUNC",
		PlannedFiles: []dc.PlannedFile{{Path: "escape/newfile.txt", AllowedChange: dc.ChangeModify}},
	}
	d := FileGate{Root: root, HardRules: true}.EvaluateFileChange("escape/newfile.txt", task, dc.OpWrite, false)
	if !d.Blocked() || d.Rule != RuleOutsideRoot {
		t.Fatalf("FileGate allowed write through outside junction: %+v", d)
	}
}

func TestNormalizeRepoPathDanglingWindowsJunctionOutsideRepo(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside-missing")
	for _, d := range []string{root, outside} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}

	junc := filepath.Join(root, "dangling")
	createTestJunction(t, junc, outside)
	if err := os.Remove(outside); err != nil {
		t.Fatal(err)
	}

	for _, rel := range []string{"dangling", "dangling/authorized_keys", "dangling/nested/file.txt"} {
		normalized, isOutside := NormalizeRepoPath(root, rel)
		if !isOutside {
			t.Errorf("NormalizeRepoPath(%q) reported contained as %q; dangling junction points outside repo", rel, normalized)
		}
	}
}

func TestNormalizeRepoPathWindowsJunctionInsideRepoStaysContained(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	target := filepath.Join(root, "crates", "real-crate")
	if err := os.MkdirAll(target, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(target, "lib.rs"), []byte("pub fn ok() {}"), 0o600); err != nil {
		t.Fatal(err)
	}

	junc := filepath.Join(root, "linked-crate")
	createTestJunction(t, junc, target)

	normalized, isOutside := NormalizeRepoPath(root, "linked-crate/lib.rs")
	if isOutside {
		t.Fatalf("NormalizeRepoPath(linked-crate/lib.rs) reported outside (normalized=%q); target is inside repo", normalized)
	}
	if normalized != "crates/real-crate/lib.rs" {
		t.Errorf("NormalizeRepoPath(linked-crate/lib.rs) = %q, want %q", normalized, "crates/real-crate/lib.rs")
	}
}

func TestIsOutsideCredentialTargetBehindWindowsJunction(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	outsideSecrets := filepath.Join(base, "host-secrets")
	for _, d := range []string{root, outsideSecrets} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(outsideSecrets, ".env"), []byte("SECRET=1"), 0o600); err != nil {
		t.Fatal(err)
	}

	junc := filepath.Join(root, "alias")
	createTestJunction(t, junc, outsideSecrets)

	if !isOutsideCredentialTarget(filepath.Join(junc, ".env")) {
		t.Fatalf("isOutsideCredentialTarget did not detect .env behind a Windows junction")
	}

	// Even when the target directory is named "secrets" externally and aliased
	// under an innocuous name inside the repo, resolving the junction exposes it.
	outsideNamedSecrets := filepath.Join(base, "secrets")
	if err := os.MkdirAll(outsideNamedSecrets, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(outsideNamedSecrets, "token.txt"), []byte("tok"), 0o600); err != nil {
		t.Fatal(err)
	}
	innocent := filepath.Join(root, "docs-link")
	createTestJunction(t, innocent, outsideNamedSecrets)

	if !isOutsideCredentialTarget(filepath.Join(innocent, "token.txt")) {
		t.Fatalf("isOutsideCredentialTarget did not detect token.txt under a junction targeting an external secrets directory")
	}
}
