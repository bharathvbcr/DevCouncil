package devmap

import (
	"os"
	"path/filepath"
	"testing"
)

func TestResolveStateDirWithRootPrecedence(t *testing.T) {
	stateRoot, err := filepath.Abs(filepath.FromSlash("/mnt/state/devmap"))
	if err != nil {
		t.Fatal(err)
	}
	flatHome, err := filepath.Abs(filepath.FromSlash("/var/flat-home"))
	if err != nil {
		t.Fatal(err)
	}
	root := filepath.FromSlash("/nonexistent/projects/DevCouncil")
	dirs := func(present ...string) func(string) bool {
		set := map[string]bool{}
		for _, p := range present {
			set[filepath.Join(root, p)] = true
		}
		return func(p string) bool { return set[p] }
	}

	if got := ResolveStateDirWithRoot(root, flatHome, stateRoot, dirs(".devmap", ".devcouncil")); got != flatHome {
		t.Fatalf("DEVMAP_HOME should beat DEVMAP_STATE_ROOT: got %q, want %q", got, flatHome)
	}

	gotScoped := ResolveStateDirWithRoot(root, "", stateRoot, dirs(".devmap", ".devcouncil"))
	wantScoped := filepath.Join(stateRoot, ScopedWorktreesSubdir, ScopedWorktreeDirName(root))
	if gotScoped != wantScoped {
		t.Fatalf("DEVMAP_STATE_ROOT: got %q, want %q", gotScoped, wantScoped)
	}

	if got := ResolveStateDirWithRoot(root, "", "relative/state", dirs(".devcouncil")); got != filepath.Join(root, ".devcouncil") {
		t.Fatalf("relative DEVMAP_STATE_ROOT should fall through: got %q", got)
	}
	if got := ResolveStateDirWithRoot(root, "", "", dirs(".devcouncil")); got != filepath.Join(root, ".devcouncil") {
		t.Fatalf("empty DEVMAP_STATE_ROOT should fall through: got %q", got)
	}
}

func TestStateDirWithEnvAndSymlinks(t *testing.T) {
	base := t.TempDir()
	stateRoot := filepath.Join(base, "state-vol")
	realWT := filepath.Join(base, "real-wt")
	linkWT := filepath.Join(base, "link-wt")
	if err := os.MkdirAll(realWT, 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv(DevmapHomeEnv, "")
	t.Setenv(DevmapStateRootEnv, stateRoot)

	gotReal := StateDir(realWT)
	if err := os.Symlink(realWT, linkWT); err == nil {
		gotLink := StateDir(linkWT)
		if gotReal != gotLink {
			t.Fatalf("symlinked root mismatch: real=%q, link=%q", gotReal, gotLink)
		}
	}
}
