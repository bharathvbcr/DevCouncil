package safefile

import (
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

func TestResolvePathAndReparseDetectors(t *testing.T) {
	dir := t.TempDir()
	realDir, err := ResolvePath(dir)
	if err != nil {
		t.Fatalf("ResolvePath(%q): %v", dir, err)
	}
	sub := filepath.Join(realDir, "sub")
	if err := os.Mkdir(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	file := filepath.Join(sub, "plain.txt")
	if err := os.WriteFile(file, []byte("ok"), 0o600); err != nil {
		t.Fatal(err)
	}

	fi, err := os.Lstat(sub)
	if err != nil {
		t.Fatal(err)
	}
	if IsReparsePoint(fi) {
		t.Errorf("IsReparsePoint(ordinary dir) = true, want false")
	}
	if IsReparsePoint(nil) {
		t.Errorf("IsReparsePoint(nil) = true, want false")
	}
	if IsReparseDirEntry(nil) {
		t.Errorf("IsReparseDirEntry(nil) = true, want false")
	}

	resolvedFile, err := ResolvePath(file)
	if err != nil {
		t.Fatalf("ResolvePath(%q): %v", file, err)
	}
	if resolvedFile != file {
		t.Errorf("ResolvePath(%q) = %q, want %q", file, resolvedFile, file)
	}

	if runtime.GOOS == "windows" {
		return
	}
	link := filepath.Join(realDir, "link")
	if err := os.Symlink(sub, link); err != nil {
		t.Skipf("symlink unavailable: %v", err)
	}
	lfi, err := os.Lstat(link)
	if err != nil {
		t.Fatal(err)
	}
	if !IsReparsePoint(lfi) {
		t.Errorf("IsReparsePoint(symlink) = false, want true")
	}
	resolvedLink, err := ResolvePath(filepath.Join(link, "plain.txt"))
	if err != nil {
		t.Fatalf("ResolvePath(symlink/plain.txt): %v", err)
	}
	if resolvedLink != file {
		t.Errorf("ResolvePath(symlink/plain.txt) = %q, want %q", resolvedLink, file)
	}

	ents, err := os.ReadDir(realDir)
	if err != nil {
		t.Fatal(err)
	}
	for _, e := range ents {
		if e.Name() == "link" && !IsReparseDirEntry(e) {
			t.Errorf("IsReparseDirEntry(symlink) = false, want true")
		}
		if e.Name() == "sub" && IsReparseDirEntry(e) {
			t.Errorf("IsReparseDirEntry(dir) = true, want false")
		}
	}
}
