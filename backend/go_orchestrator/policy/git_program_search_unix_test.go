//go:build unix

package policy

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestASearchForGitThatIsOutOfTimeFindsNone(t *testing.T) {
	r := newVerifyRepo(t)
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if git, err := findGit(ctx, r.main); err == nil {
		t.Errorf("found %s", git.Path)
	}
	if _, err := findGit(t.Context(), r.main); err != nil {
		t.Errorf("the search that did not end was kept: %v", err)
	}
}

// An empty root is the working folder, so what was found is for that one only.
func TestTheGitFoundInOneFolderIsNotUsedInAnother(t *testing.T) {
	repos := []string{newVerifyRepo(t).main, newVerifyRepo(t).main}
	var path []string
	for _, repo := range repos {
		plantProgram(t, filepath.Join(repo, "bin", "git"))
		path = append(path, filepath.Join(repo, "bin"))
	}
	t.Setenv("PATH", strings.Join(path, string(os.PathListSeparator)))
	for at, other := range []int{1, 0} {
		t.Chdir(repos[at])
		git, err := findGit(t.Context(), "")
		if err != nil || filepath.Dir(git.Path) != path[other] {
			t.Errorf("from %s: %q (%v), want the one in %s", repos[at], git.Path, err, path[other])
		}
	}
}

// BenchmarkSearchForGit has a repository with 60 worktrees and 60 folders on
// PATH, half of them in worktrees.
func BenchmarkSearchForGit(b *testing.B) {
	base := b.TempDir()
	repo := filepath.Join(base, "repo")
	run := func(args ...string) {
		if out, err := exec.Command("git", append([]string{"-C", base, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...).CombinedOutput(); err != nil {
			b.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	run("init", "-q", repo)
	run("-C", repo, "commit", "-q", "--allow-empty", "-m", "one")
	var path []string
	for i := range 60 {
		worktree := filepath.Join(base, fmt.Sprintf("worktree-%d", i))
		run("-C", repo, "worktree", "add", "-q", "--detach", worktree)
		dir := filepath.Join(worktree, "a", "b", "bin")
		if i%2 == 0 {
			dir = filepath.Join(base, "installed", fmt.Sprint(i), "bin")
		}
		if err := os.MkdirAll(dir, 0o755); err != nil {
			b.Fatal(err)
		}
		path = append(path, dir)
	}
	b.Setenv("PATH", strings.Join(append(path, os.Getenv("PATH")), string(os.PathListSeparator)))
	for b.Loop() {
		if _, err := searchGit(b.Context(), repo); err != nil {
			b.Fatal(err)
		}
	}
}
