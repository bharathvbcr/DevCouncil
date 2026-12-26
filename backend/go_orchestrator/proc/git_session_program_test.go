package proc

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// plantScript writes a program that records in marker that it ran, and then does
// what then says.
func plantScript(t *testing.T, path, marker, then string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	// #nosec G306 -- an executable stand-in; the execute bit is the point.
	if err := os.WriteFile(path, []byte("#!/bin/sh\necho ran >> '"+marker+"'\n"+then+"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
}

// readsWithoutRunning makes the reads that ask for the version, the config and
// the submodules, and wants right answers and no marker.
func readsWithoutRunning(t *testing.T, root, marker string) {
	t.Helper()
	session, err := NewGitSession(root)
	if err != nil {
		t.Fatal(err)
	}
	for _, read := range []struct{ args, want string }{
		{"rev-parse --abbrev-ref HEAD", "side"},
		{"diff HEAD --name-only", "a.txt"},
	} {
		got, err := session.Run(t.Context(), 1<<20, strings.Fields(read.args)...)
		if err != nil || strings.TrimSpace(string(got.Stdout)) != read.want {
			t.Errorf("git %s said %q (%v), want %q", read.args, got.Stdout, err, read.want)
		}
	}
	if dirty, err := session.DirtySubmodules(t.Context()); err != nil || len(dirty) != 0 {
		t.Errorf("dirty submodules %q (%v), want none", dirty, err)
	}
	if _, err := os.Stat(marker); !errors.Is(err, os.ErrNotExist) {
		t.Errorf("a program of the repository ran (%v)", err)
	}
}

// changedLinkedWorktree is a repository and a linked worktree of it, on the
// branch side, with a change in a.txt.
func changedLinkedWorktree(t *testing.T) (main, linked string) {
	t.Helper()
	main = gitRepo(t)
	linked = filepath.Join(t.TempDir(), "linked")
	gitRun(t, main, "worktree", "add", "-q", "-b", "side", linked)
	if err := os.WriteFile(filepath.Join(linked, "a.txt"), []byte("changed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	return main, linked
}

func putFirstOnPath(t *testing.T, dirs ...string) {
	t.Helper()
	searchPath(t, append(dirs, filepath.SplitList(os.Getenv("PATH"))...)...)
}

// What the main checkout carries is as much the repository's as what the linked
// worktree does.
func TestAGitSessionInALinkedWorktreeRunsNoGitOfTheMainCheckout(t *testing.T) {
	main, linked := changedLinkedWorktree(t)
	marker := filepath.Join(t.TempDir(), "ran")
	plantScript(t, filepath.Join(main, "bin", "git"), marker, "exit 0")
	putFirstOnPath(t, filepath.Join(main, "bin"))
	readsWithoutRunning(t, linked, marker)
}

// A git that is a script finds what it starts on PATH, and nothing there is from
// a checkout of the repository.
func TestAGitSessionsScriptStartsNothingOfTheRepository(t *testing.T) {
	main, linked := changedLinkedWorktree(t)
	real := mustLookGit(t, linked).Path
	marker, installed := filepath.Join(t.TempDir(), "ran"), filepath.Join(t.TempDir(), "bin")
	for _, dir := range []string{main, linked} {
		plantScript(t, filepath.Join(dir, "bin", "git-helper"), marker, "exit 0")
	}
	started := filepath.Join(t.TempDir(), "started")
	plantScript(t, filepath.Join(installed, "git"), started, "git-helper 2>/dev/null\nexec '"+real+"' \"$@\"")
	putFirstOnPath(t, filepath.Join(main, "bin"), filepath.Join(linked, "bin"), installed)
	readsWithoutRunning(t, linked, marker)
	if _, err := os.Stat(started); err != nil {
		t.Errorf("premise: the script was not asked: %v", err)
	}
}

// A component has the same boundary as git, and a refused one stays refused.
func TestAComponentOfAnotherCheckoutIsRefused(t *testing.T) {
	for _, in := range []string{"repo/bin", "relative/bin", "unrecorded/bin", "disguised/bin"} {
		t.Run(in, func(t *testing.T) {
			base := t.TempDir()
			repositories(t, base)
			carried, installed := filepath.Join(base, filepath.FromSlash(in)), filepath.Join(base, "usr", "bin")
			for _, dir := range []string{carried, installed} {
				writeExecutable(t, filepath.Join(dir, toolFile))
			}
			linked := filepath.Join(base, "linked")
			searchPath(t, carried, installed)
			if got, err := ResolveComponent(searchedTool, linked, Override{}); !errors.Is(err, ErrRepositoryLocal) {
				t.Errorf("found %q (%v)", got, err)
			}
			searchPath(t, installed)
			if _, err := ResolveComponent(searchedTool, linked, Override{}); err != nil {
				t.Errorf("premise: %v", err)
			}
		})
	}
}
