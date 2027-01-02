package repomap

import (
	"os"
	"path/filepath"
	"testing"
)

// TestResolveStateDirPrecedence pins the four rungs of DevMap's rule
// (rust/devmap-extract/src/paths.rs, resolve_state_dir) so a drift between the
// two implementations fails here rather than as a gate reading a stale graph.
func TestResolveStateDirPrecedence(t *testing.T) {
	root := filepath.FromSlash("/repo")
	dirs := func(present ...string) func(string) bool {
		set := map[string]bool{}
		for _, p := range present {
			set[filepath.Join(root, p)] = true
		}
		return func(p string) bool { return set[p] }
	}
	// Rooted is not absolute on Windows ("\elsewhere\state" has no drive and
	// would be joined onto the root), so the absolute home gets its drive.
	abs, err := filepath.Abs(filepath.FromSlash("/elsewhere/state"))
	if err != nil {
		t.Fatal(err)
	}
	cases := []struct {
		name  string
		home  string
		isDir func(string) bool
		want  string
	}{
		{"absolute home wins over both dirs", abs, dirs(".devmap", ".devcouncil"), abs},
		{"relative home joins the root", "custom", dirs(".devcouncil"), filepath.Join(root, "custom")},
		{"empty home is unset", "", dirs(".devcouncil"), filepath.Join(root, ".devcouncil")},
		{"standalone precedes legacy", "", dirs(".devmap", ".devcouncil"), filepath.Join(root, ".devmap")},
		{"legacy when only legacy exists", "", dirs(".devcouncil"), filepath.Join(root, ".devcouncil")},
		{"standalone when neither exists", "", dirs(), filepath.Join(root, ".devmap")},
	}
	for _, c := range cases {
		if got := ResolveStateDir(root, c.home, c.isDir); got != c.want {
			t.Errorf("%s: ResolveStateDir = %q, want %q", c.name, got, c.want)
		}
	}
}

// TestCodeGraphPathReadsTheFilesystem checks the wrapper consults real
// directories and the environment, not only the pure resolver.
func TestCodeGraphPathReadsTheFilesystem(t *testing.T) {
	t.Setenv(DevmapHomeEnv, "")
	root := t.TempDir()
	if err := os.Mkdir(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
		t.Fatal(err)
	}
	want := filepath.Join(root, ".devcouncil", "graph", "code_graph.json")
	if got := CodeGraphPath(root); got != want {
		t.Fatalf("CodeGraphPath = %q, want %q", got, want)
	}
	// A file named .devmap is not a state directory.
	if err := os.WriteFile(filepath.Join(root, ".devmap"), nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if got := CodeGraphPath(root); got != want {
		t.Fatalf("with a .devmap file: CodeGraphPath = %q, want %q", got, want)
	}
	home := t.TempDir()
	t.Setenv(DevmapHomeEnv, home)
	if got, want := CodeGraphPath(root), filepath.Join(home, "graph", "code_graph.json"); got != want {
		t.Fatalf("with DEVMAP_HOME: CodeGraphPath = %q, want %q", got, want)
	}
}

func TestStorePathPrecedence(t *testing.T) {
	t.Run("default_standalone_dir", func(t *testing.T) {
		t.Setenv(DevmapHomeEnv, "")
		root := t.TempDir()
		want := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})

	t.Run("legacy_devcouncil_dir", func(t *testing.T) {
		t.Setenv(DevmapHomeEnv, "")
		root := t.TempDir()
		if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
			t.Fatal(err)
		}
		want := filepath.Join(root, ".devcouncil", "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})

	t.Run("devmap_dir_beats_devcouncil_dir", func(t *testing.T) {
		t.Setenv(DevmapHomeEnv, "")
		root := t.TempDir()
		if err := os.MkdirAll(filepath.Join(root, ".devcouncil"), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.MkdirAll(filepath.Join(root, ".devmap"), 0o755); err != nil {
			t.Fatal(err)
		}
		want := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})

	t.Run("devmap_home_env_override", func(t *testing.T) {
		customHome := filepath.Join(t.TempDir(), "custom-home")
		t.Setenv(DevmapHomeEnv, customHome)
		root := t.TempDir()
		want := filepath.Join(customHome, "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})
}

func TestResolveStateDirWithRootPrecedenceAndSymlinks(t *testing.T) {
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

	// Rung 1: DEVMAP_HOME beats DEVMAP_STATE_ROOT and in-repo dirs.
	if got := ResolveStateDirWithRoot(root, flatHome, stateRoot, dirs(".devmap", ".devcouncil")); got != flatHome {
		t.Fatalf("DEVMAP_HOME should win: got %q, want %q", got, flatHome)
	}

	// Rung 2: absolute DEVMAP_STATE_ROOT beats in-repo .devmap and .devcouncil.
	gotScoped := ResolveStateDirWithRoot(root, "", stateRoot, dirs(".devmap", ".devcouncil"))
	wantScoped := filepath.Join(stateRoot, ScopedWorktreesSubdir, ScopedWorktreeDirName(root))
	if gotScoped != wantScoped {
		t.Fatalf("DEVMAP_STATE_ROOT: got %q, want %q", gotScoped, wantScoped)
	}

	// Distinct worktrees receive distinct scoped directories.
	wt2 := filepath.FromSlash("/nonexistent/projects/DevCouncil-wt2")
	gotWT2 := ResolveStateDirWithRoot(wt2, "", stateRoot, dirs())
	if gotWT2 == gotScoped {
		t.Fatalf("distinct worktrees collided on %q", gotScoped)
	}

	// Relative and empty DEVMAP_STATE_ROOT fall through to in-repo dirs.
	if got := ResolveStateDirWithRoot(root, "", "relative/state", dirs(".devcouncil")); got != filepath.Join(root, ".devcouncil") {
		t.Fatalf("relative DEVMAP_STATE_ROOT should fall through: got %q", got)
	}
	if got := ResolveStateDirWithRoot(root, "", "", dirs(".devcouncil")); got != filepath.Join(root, ".devcouncil") {
		t.Fatalf("empty DEVMAP_STATE_ROOT should fall through: got %q", got)
	}

	// Symlinked roots canonicalize to the same scoped directory.
	base := t.TempDir()
	realDir := filepath.Join(base, "real-wt")
	linkDir := filepath.Join(base, "link-wt")
	if err := os.MkdirAll(realDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(realDir, linkDir); err == nil {
		gotReal, ok1 := ScopedStateDir(realDir, stateRoot)
		gotLink, ok2 := ScopedStateDir(linkDir, stateRoot)
		if !ok1 || !ok2 || gotReal != gotLink {
			t.Fatalf("symlinked root mismatch: real=%q (%v), link=%q (%v)", gotReal, ok1, gotLink, ok2)
		}
	}
}
