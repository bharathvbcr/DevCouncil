//go:build unix

package policy

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// dottedRepo is a checkout whose link leads below the top of a worktree of the
// same repository, and whose far leads below the top of another one. Both hold a
// file of credentials. data is a file in the checkout and a folder there.
func dottedRepo(t *testing.T) (main, linked string) {
	t.Helper()
	r := newVerifyRepo(t)
	save := func(repo string, names ...string) {
		for _, name := range names {
			path := filepath.Join(repo, filepath.FromSlash(name))
			mustMkdir(t, filepath.Dir(path))
			if err := os.WriteFile(path, []byte("x"), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		gitIn(t, repo, "add", "-f", ".")
		gitIn(t, repo, "commit", "-q", "-m", "two")
	}
	save(r.main, "data", "src/a.txt")
	save(r.linked, ".env", "sub/a.txt", "data/.env")
	other := filepath.Join(filepath.Dir(r.main), "other")
	gitIn(t, filepath.Dir(r.main), "clone", "-q", r.linked, other)
	mustSymlink(t, filepath.Join(r.linked, "sub"), filepath.Join(r.main, "link"))
	mustSymlink(t, filepath.Join(other, "sub"), filepath.Join(r.main, "far"))
	return r.main, r.linked
}

func TestAFolderGitChangesToIsTheOneJudged(t *testing.T) {
	main, linked := dottedRepo(t)
	for _, folder := range []string{"link/..", "far/..", "src/../link/.."} {
		for _, written := range []string{folder, main + "/" + folder} {
			for _, operand := range []string{".", "data"} {
				line := "git -C " + written + " checkout " + operand
				if d := judgeLine(main, line); d.Action != Deny || d.Severity != Hard {
					t.Errorf("%s: %+v", line, d)
				}
			}
			if root, ok := SameRegisteredWorktree(main, written); ok {
				t.Errorf("%s was taken for %s", written, root)
			}
		}
	}
	// Folders the text names rightly are judged by what is in them.
	for line, refused := range map[string]bool{
		"git checkout src":                          false,
		"git -C src/.. checkout src":                false,
		"git -C " + main + "/src/.. checkout src":   false,
		"git -C ../linked checkout sub":             false,
		"git -C ../linked checkout .":               true,
		"git -C " + linked + "/sub/.. checkout .":   true,
		"git -C " + linked + "/sub/.. checkout sub": false,
		"git -C ../linked -C ../repo checkout src":  false,
		"git -C ../linked -C ../repo checkout data": false,
		"git -C ../repo -C ../linked checkout data": true,
		"git -C src/../../linked checkout data":     true,
	} {
		// Without a task every one of these is refused, but not for good.
		if d := judgeLine(main, line); (d.Severity == Hard) != refused {
			t.Errorf("%s: want refused for good %v, got %+v", line, refused, d)
		}
	}
}

// A record names its worktree in full, so none is found from a relative root. Git
// starts elsewhere, and what it is told to repair on the way is named in full.
func TestARelativeRootNamesNoWorktree(t *testing.T) {
	repo, worktree := relocatedWorktree(t)
	notes := filepath.Join(t.TempDir(), "asked")
	standInGit(t, "printf '%s\\n' \"$@\" >> '"+notes+"'; real \"$@\"")
	t.Chdir(repo)
	if root, ok := SameRegisteredWorktree(".", filepath.Join("..", filepath.Base(worktree))); ok {
		t.Errorf("relative root: the worktree was taken for %s", root)
	}
	text, err := os.ReadFile(notes)
	if err != nil {
		t.Fatalf("premise: relative root: git was asked: %v", err)
	}
	for word := range strings.SplitSeq(string(text), "\n") {
		if strings.HasPrefix(word, ".") {
			t.Errorf("relative root: git was given %q", word)
		}
	}
}

// What went wrong can name a place on this machine, and an agent reads the reason.
func TestARefusalDoesNotSayWhyGitDidNotAnswer(t *testing.T) {
	r := newVerifyRepo(t)
	t.Setenv("PATH", filepath.Join(r.main, "bin"))
	mustMkdir(t, filepath.Join(r.main, "bin"))
	if err := os.WriteFile(filepath.Join(r.main, "bin", "git"), []byte("x"), 0o755); err != nil {
		t.Fatal(err)
	}
	d := judgeLine(r.main, "git checkout .")
	if d.Action != Deny || d.Severity != Hard || !strings.Contains(d.Reason, "(git could not list them)") || strings.Contains(d.Reason, r.main) {
		t.Errorf("%+v", d)
	}
}
