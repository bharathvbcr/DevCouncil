package safefile

import (
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

func TestNormalizeWindowsFinalPath(t *testing.T) {
	cases := []struct {
		in   string
		want string
	}{
		{in: `\\?\C:\Users\alice\repo`, want: `C:\Users\alice\repo`},
		{in: `\\?\D:\`, want: `D:\`},
		{in: `\\?\UNC\server\share\dir\file.txt`, want: `\\server\share\dir\file.txt`},
		{in: `\\?\unc\server\share\dir`, want: `\\server\share\dir`},
		{in: `\??\C:\Users\alice\repo`, want: `C:\Users\alice\repo`},
		{in: `\??\UNC\server\share\dir`, want: `\\server\share\dir`},
		{in: `C:\Users\alice\repo`, want: `C:\Users\alice\repo`},
		{in: `/tmp/repo/file.go`, want: `/tmp/repo/file.go`},
		{in: "", want: ""},
	}
	for _, tc := range cases {
		if got := normalizeWindowsFinalPath(tc.in); got != tc.want {
			t.Errorf("normalizeWindowsFinalPath(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestEvalSymlinksAndIsLinkOrReparsePoint(t *testing.T) {
	dir := t.TempDir()
	realFile := filepath.Join(dir, "target.txt")
	if err := os.WriteFile(realFile, []byte("ok"), 0o600); err != nil {
		t.Fatal(err)
	}

	resolvedReal, err := EvalSymlinks(realFile)
	if err != nil {
		t.Fatalf("EvalSymlinks(%q): %v", realFile, err)
	}
	info, err := os.Lstat(realFile)
	if err != nil {
		t.Fatal(err)
	}
	if IsLinkOrReparsePoint(info) {
		t.Fatalf("regular file reported as link or reparse point")
	}
	if IsLinkOrReparsePoint(nil) {
		t.Fatalf("nil FileInfo reported as link or reparse point")
	}

	linkPath := filepath.Join(dir, "link.txt")
	if err := os.Symlink(realFile, linkPath); err != nil {
		if runtime.GOOS == "windows" {
			t.Skipf("symlink creation unavailable without privilege: %v", err)
		}
		t.Fatal(err)
	}
	resolvedLink, err := EvalSymlinks(linkPath)
	if err != nil {
		t.Fatalf("EvalSymlinks(%q): %v", linkPath, err)
	}
	if resolvedLink != resolvedReal {
		t.Fatalf("EvalSymlinks(%q) = %q, want %q", linkPath, resolvedLink, resolvedReal)
	}
	linkInfo, err := os.Lstat(linkPath)
	if err != nil {
		t.Fatal(err)
	}
	if !IsLinkOrReparsePoint(linkInfo) {
		t.Fatalf("symlink not reported as link or reparse point")
	}

	entries, err := os.ReadDir(dir)
	if err != nil {
		t.Fatal(err)
	}
	sawLink := false
	for _, de := range entries {
		isLink, err := IsDirEntryLinkOrReparsePoint(de)
		if err != nil {
			t.Fatalf("IsDirEntryLinkOrReparsePoint(%q): %v", de.Name(), err)
		}
		if de.Name() == "link.txt" {
			sawLink = true
			if !isLink {
				t.Fatalf("DirEntry for symlink not reported as link or reparse point")
			}
		} else if isLink {
			t.Fatalf("DirEntry %q unexpectedly reported as link or reparse point", de.Name())
		}
	}
	if !sawLink {
		t.Fatal("did not see link.txt in ReadDir")
	}
}
