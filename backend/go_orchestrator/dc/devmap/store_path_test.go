package devmap

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
)

func TestStorePathPrecedence(t *testing.T) {
	t.Run("default_standalone_dir", func(t *testing.T) {
		t.Setenv(repomap.DevmapHomeEnv, "")
		root := t.TempDir()
		want := filepath.Join(root, ".devmap", "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})

	t.Run("legacy_devcouncil_dir", func(t *testing.T) {
		t.Setenv(repomap.DevmapHomeEnv, "")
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
		t.Setenv(repomap.DevmapHomeEnv, "")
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
		t.Setenv(repomap.DevmapHomeEnv, customHome)
		root := t.TempDir()
		want := filepath.Join(customHome, "codeintel", "devmap.sqlite")
		if got := StorePath(root); got != want {
			t.Fatalf("StorePath(%q) = %q, want %q", root, got, want)
		}
	})
}
