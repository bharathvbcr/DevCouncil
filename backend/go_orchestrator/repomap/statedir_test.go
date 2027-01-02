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
		{"absolute home wins over both dirs and scopes by root", abs, dirs(".devmap", ".devcouncil"), ScopedHomeStateDir(abs, root)},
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

	// Distinct worktrees under the same absolute DEVMAP_HOME must never alias.
	wt1 := filepath.FromSlash("/work/app")
	wt2 := filepath.FromSlash("/work/app-wt1")
	sameLeaf := filepath.FromSlash("/other/app")
	s1 := ResolveStateDir(wt1, abs, dirs())
	s2 := ResolveStateDir(wt2, abs, dirs())
	s3 := ResolveStateDir(sameLeaf, abs, dirs())
	if s1 == s2 || s1 == s3 || s2 == s3 {
		t.Fatalf("distinct roots aliased under absolute DEVMAP_HOME: %q, %q, %q", s1, s2, s3)
	}
	if got := leafSlug(filepath.FromSlash("/home/user/My Project (v2)")); got != "my-project-v2" {
		t.Fatalf("leafSlug = %q, want %q", got, "my-project-v2")
	}
	if got := leafSlug(filepath.FromSlash("/")); got != "worktree" {
		t.Fatalf("leafSlug(/) = %q, want %q", got, "worktree")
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
	if got, want := CodeGraphPath(root), filepath.Join(ScopedHomeStateDir(home, root), "graph", "code_graph.json"); got != want {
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
		want := filepath.Join(ScopedHomeStateDir(customHome, root), "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})
}
