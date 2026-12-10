//go:build windows

package safefile

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func createJunction(t *testing.T, link, target string) {
	t.Helper()
	cmd := exec.Command("cmd", "/c", "mklink", "/J", link, target)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("mklink /J %s %s failed: %v\n%s", link, target, err, out)
	}
}

func TestEvalSymlinksFollowsWindowsJunction(t *testing.T) {
	base := t.TempDir()
	targetDir := filepath.Join(base, "real-target")
	if err := os.MkdirAll(targetDir, 0o755); err != nil {
		t.Fatal(err)
	}
	targetFile := filepath.Join(targetDir, "secret.txt")
	if err := os.WriteFile(targetFile, []byte("secret"), 0o600); err != nil {
		t.Fatal(err)
	}
	junction := filepath.Join(base, "junc")
	createJunction(t, junction, targetDir)

	resolvedDir, err := EvalSymlinks(junction)
	if err != nil {
		t.Fatalf("EvalSymlinks(junction) error: %v", err)
	}
	wantDir, err := EvalSymlinks(targetDir)
	if err != nil {
		t.Fatalf("EvalSymlinks(targetDir) error: %v", err)
	}
	if !strings.EqualFold(resolvedDir, wantDir) {
		t.Fatalf("EvalSymlinks(%q) = %q, want %q", junction, resolvedDir, wantDir)
	}

	resolvedFile, err := EvalSymlinks(filepath.Join(junction, "secret.txt"))
	if err != nil {
		t.Fatalf("EvalSymlinks(junction/secret.txt) error: %v", err)
	}
	wantFile, err := EvalSymlinks(targetFile)
	if err != nil {
		t.Fatalf("EvalSymlinks(targetFile) error: %v", err)
	}
	if !strings.EqualFold(resolvedFile, wantFile) {
		t.Fatalf("EvalSymlinks(junction/secret.txt) = %q, want %q", resolvedFile, wantFile)
	}

	fi, err := os.Lstat(junction)
	if err != nil {
		t.Fatal(err)
	}
	if !IsLinkOrReparsePoint(fi) {
		t.Fatalf("IsLinkOrReparsePoint(junction) = false, want true")
	}

	entries, err := os.ReadDir(base)
	if err != nil {
		t.Fatal(err)
	}
	sawJunction := false
	for _, de := range entries {
		if de.Name() == "junc" {
			sawJunction = true
			isLink, err := IsDirEntryLinkOrReparsePoint(de)
			if err != nil {
				t.Fatalf("IsDirEntryLinkOrReparsePoint(junc): %v", err)
			}
			if !isLink {
				t.Fatalf("IsDirEntryLinkOrReparsePoint(junc) = false, want true")
			}
		}
	}
	if !sawJunction {
		t.Fatal("did not observe junc in ReadDir")
	}
}

func TestEvalSymlinksDanglingWindowsJunction(t *testing.T) {
	base := t.TempDir()
	targetDir := filepath.Join(base, "ephemeral")
	if err := os.MkdirAll(targetDir, 0o755); err != nil {
		t.Fatal(err)
	}
	junction := filepath.Join(base, "dangling")
	createJunction(t, junction, targetDir)
	if err := os.Remove(targetDir); err != nil {
		t.Fatal(err)
	}

	if _, err := EvalSymlinks(junction); err == nil {
		t.Fatalf("EvalSymlinks(dangling junction) succeeded, want error")
	}
	fi, err := os.Lstat(junction)
	if err != nil {
		t.Fatal(err)
	}
	if !IsLinkOrReparsePoint(fi) {
		t.Fatalf("IsLinkOrReparsePoint(dangling junction) = false, want true")
	}
	target, err := Readlink(junction)
	if err != nil {
		t.Fatalf("Readlink(dangling junction) error: %v", err)
	}
	if !strings.EqualFold(filepath.Clean(target), filepath.Clean(targetDir)) {
		t.Fatalf("Readlink(dangling junction) = %q, want %q", target, targetDir)
	}
}
