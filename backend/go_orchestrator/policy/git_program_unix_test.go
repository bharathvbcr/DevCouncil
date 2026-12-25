//go:build unix

package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// plantProgram writes a program that notes that it ran, and says nothing else.
func plantProgram(t *testing.T, path string) (ran func() bool) {
	t.Helper()
	marker := filepath.Join(t.TempDir(), "ran")
	mustMkdir(t, filepath.Dir(path))
	if err := os.WriteFile(path, []byte("#!/bin/sh\n: > '"+marker+"'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	return func() bool {
		_, err := os.Stat(marker)
		return err == nil
	}
}

func firstOnPath(t *testing.T, dirs ...string) {
	t.Helper()
	t.Setenv("PATH", strings.Join(append(dirs, os.Getenv("PATH")), string(os.PathListSeparator)))
	if first, err := exec.LookPath("git"); err != nil || filepath.Dir(first) != dirs[0] {
		t.Fatalf("premise: git is %s (%v), not the one in %s", first, err, dirs[0])
	}
}

// askGit puts both questions about files to git and fails unless they are
// answered.
func askGit(t *testing.T, root string) {
	t.Helper()
	if d := askAboutTree(root); d.Blocked() {
		t.Errorf("a saved tree: %+v", d)
	}
	if d := judgeLine(root, "git checkout ."); d.Severity == Hard {
		t.Errorf("a pattern: %+v", d)
	}
}

func savedTreeRepo(t *testing.T) verifyRepo {
	t.Helper()
	r := newVerifyRepo(t)
	gitIn(t, r.main, "update-ref", "refs/gitpulse/turns/k/1", "HEAD")
	return r
}

func TestTheGitThatIsAskedIsOutsideTheCheckout(t *testing.T) {
	for name, place := range map[string]func(t *testing.T, r verifyRepo) (root, program, dir string){
		"in the checkout": func(t *testing.T, r verifyRepo) (string, string, string) {
			dir := filepath.Join(r.main, ".venv", "bin")
			return r.main, filepath.Join(dir, "git"), dir
		},
		"in the main checkout": func(t *testing.T, r verifyRepo) (string, string, string) {
			dir := filepath.Join(r.main, ".venv", "bin")
			return r.linked, filepath.Join(dir, "git"), dir
		},
		"in a linked worktree": func(t *testing.T, r verifyRepo) (string, string, string) {
			dir := filepath.Join(r.linked, ".venv", "bin")
			return r.main, filepath.Join(dir, "git"), dir
		},
		"through a folder that leads in": func(t *testing.T, r verifyRepo) (string, string, string) {
			inside, dir := filepath.Join(r.main, "tools"), filepath.Join(longTempDir(t), "bin")
			mustMkdir(t, inside)
			mustSymlink(t, inside, dir)
			return r.main, filepath.Join(inside, "git"), dir
		},
		"through a program that leads in": func(t *testing.T, r verifyRepo) (string, string, string) {
			program, dir := filepath.Join(r.main, "tools", "git"), longTempDir(t)
			mustSymlink(t, program, filepath.Join(dir, "git"))
			return r.main, program, dir
		},
		"through a folder that leads out": func(t *testing.T, r verifyRepo) (string, string, string) {
			outside, dir := longTempDir(t), filepath.Join(r.main, "bin")
			mustSymlink(t, outside, dir)
			return r.main, filepath.Join(outside, "git"), dir
		},
	} {
		t.Run(name, func(t *testing.T) {
			root, program, dir := place(t, savedTreeRepo(t))
			ran := plantProgram(t, program)
			firstOnPath(t, dir)
			askGit(t, root)
			if ran() {
				t.Error("the git in the checkout was started")
			}

			t.Setenv("PATH", dir)
			wantRefusal(t, askAboutTree(root), RuleOrgForbiddenChange, "git could not list them")
			wantRefusal(t, judgeLine(root, "git checkout ."), RuleSecretPath, "could not be checked")
			if ran() {
				t.Error("the only git on PATH, in the checkout, was started")
			}
		})
	}
}

func TestARepairAsksAGitOutsideBothCheckouts(t *testing.T) {
	repo, worktree := relocatedWorktree(t)
	for _, dir := range []string{filepath.Join(repo, "bin"), filepath.Join(worktree, "bin")} {
		ran := plantProgram(t, filepath.Join(dir, "git"))
		firstOnPath(t, dir)
		t.Cleanup(func() {
			if ran() {
				t.Errorf("the git in %s was started", dir)
			}
		})
	}
	if _, ok := SameRegisteredWorktree(repo, worktree); !ok {
		t.Error("the worktree was not repaired")
	}
}

// One host judges several projects. What lies in one is outside of another.
func TestWhichGitIsAskedDependsOnTheProject(t *testing.T) {
	one, two := savedTreeRepo(t), savedTreeRepo(t)
	dir := filepath.Join(one.main, "bin")
	ran := plantProgram(t, filepath.Join(dir, "git"))
	firstOnPath(t, dir)
	askGit(t, one.main)
	if ran() {
		t.Fatal("the git in the checkout was started")
	}
	askGit(t, two.main)
	if !ran() {
		t.Fatal("premise: for the other project it is the first git")
	}
	if err := os.WriteFile(filepath.Join(dir, "git"), []byte("#!/bin/sh\nexit 1\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	askGit(t, one.main)
}

// Git starts filters and the like by name.
func TestWhatGitStartsComesFromOutsideTheCheckout(t *testing.T) {
	r := savedTreeRepo(t)
	inside, outside := filepath.Join(r.main, "bin"), longTempDir(t)
	insideRan := plantProgram(t, filepath.Join(inside, "filter-tool"))
	outsideRan := plantProgram(t, filepath.Join(outside, "filter-tool"))
	t.Setenv("PATH", strings.Join([]string{inside, outside, os.Getenv("PATH")}, string(os.PathListSeparator)))
	standInGit(t, "filter-tool; real \"$@\"")
	askGit(t, r.main)
	if insideRan() || !outsideRan() {
		t.Errorf("the one in the checkout ran: %v, the installed one: %v", insideRan(), outsideRan())
	}
}

// A git that is a script starts what its first line names.
func TestARepairAsksTheVersionWithoutTheCheckoutsPrograms(t *testing.T) {
	repo, worktree := relocatedWorktree(t)
	real, err := exec.LookPath("git")
	if err != nil {
		t.Fatal(err)
	}
	inside, wrapper := filepath.Join(repo, "bin"), longTempDir(t)
	ran := plantProgram(t, filepath.Join(inside, "bash"))
	if err := os.WriteFile(filepath.Join(wrapper, "git"), []byte("#!/usr/bin/env bash\nexec '"+real+"' \"$@\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", strings.Join([]string{inside, wrapper, os.Getenv("PATH")}, string(os.PathListSeparator)))
	if _, ok := SameRegisteredWorktree(repo, worktree); !ok {
		t.Error("the worktree was not repaired")
	}
	if ran() {
		t.Error("the bash in the checkout was started")
	}
}

// Some programs called git go by a file in the folder they start in.
func TestGitDoesNotStartInTheCheckout(t *testing.T) {
	r := savedTreeRepo(t)
	t.Chdir(r.main)
	notes := filepath.Join(t.TempDir(), "folders")
	standInGit(t, "{ pwd -P; echo \"$PWD\"; } >> '"+notes+"'; real \"$@\"")
	askGit(t, r.main)
	if d := judgeLine(".", "git checkout ."); d.Severity == Hard {
		t.Errorf("a pattern, from the working folder: %+v", d)
	}
	text, err := os.ReadFile(notes)
	if err != nil || len(text) == 0 {
		t.Fatalf("premise: git notes where it starts: %v", err)
	}
	if strings.Contains(string(text), r.main) {
		t.Errorf("git started in the checkout:\n%s", text)
	}
}
