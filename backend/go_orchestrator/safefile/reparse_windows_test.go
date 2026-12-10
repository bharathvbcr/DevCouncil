//go:build windows

package safefile

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

func createTestJunction(t *testing.T, link, target string) {
	t.Helper()
	out, err := exec.CommandContext(t.Context(), "cmd", "/c", "mklink", "/J", link, target).CombinedOutput()
	if err != nil {
		t.Skipf("creating a Windows directory junction failed: %v: %s", err, out)
	}
}

func TestIsReparsePointDetectsWindowsDirectoryJunction(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "repo")
	outside := filepath.Join(base, "outside")
	for _, d := range []string{filepath.Join(root, "ordinary"), outside} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	ordinaryFile := filepath.Join(root, "ordinary", "file.txt")
	if err := os.WriteFile(ordinaryFile, []byte("ok"), 0o644); err != nil {
		t.Fatal(err)
	}

	junction := filepath.Join(root, "j")
	createTestJunction(t, junction, outside)

	got, err := IsReparsePoint(junction)
	if err != nil {
		t.Fatalf("IsReparsePoint(%q) error: %v", junction, err)
	}
	if !got {
		t.Fatalf("IsReparsePoint(%q) = false, want true for directory junction", junction)
	}

	fi, err := os.Lstat(junction)
	if err != nil {
		t.Fatalf("os.Lstat(%q) error: %v", junction, err)
	}
	if !IsReparsePointInfo(fi) {
		t.Fatalf("IsReparsePointInfo(%q) = false, want true for directory junction", junction)
	}

	entries, err := os.ReadDir(root)
	if err != nil {
		t.Fatalf("os.ReadDir(%q) error: %v", root, err)
	}
	foundJunction := false
	for _, de := range entries {
		p := filepath.Join(root, de.Name())
		isReparse, err := IsReparsePointEntry(p, de)
		if err != nil {
			t.Fatalf("IsReparsePointEntry(%q) error: %v", p, err)
		}
		if de.Name() == "j" {
			foundJunction = true
			if !isReparse {
				t.Fatalf("IsReparsePointEntry(%q) = false, want true", p)
			}
		} else if isReparse {
			t.Fatalf("IsReparsePointEntry(%q) = true, want false for ordinary entry", p)
		}
	}
	if !foundJunction {
		t.Fatal("junction entry was not returned by os.ReadDir")
	}

	if err := CheckNoReparsePoints(root, filepath.Join(root, "ordinary", "file.txt")); err != nil {
		t.Fatalf("CheckNoReparsePoints on ordinary path returned %v, want nil", err)
	}
	if err := CheckNoReparsePoints(root, filepath.Join(junction, "nested", "new.txt")); !errors.Is(err, ErrReparsePoint) {
		t.Fatalf("CheckNoReparsePoints through junction = %v, want ErrReparsePoint", err)
	}
}
