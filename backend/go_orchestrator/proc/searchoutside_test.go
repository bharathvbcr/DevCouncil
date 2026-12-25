package proc

import (
	"context"
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

const searchedTool = "tool-under-test"

func writeText(t *testing.T, path, text string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(text), 0o644); err != nil {
		t.Fatal(err)
	}
}

func mainCheckout(t *testing.T, dir string) {
	t.Helper()
	writeText(t, filepath.Join(dir, ".git", "HEAD"), "ref: refs/heads/main\n")
}

// linkedCheckout writes what `git worktree add` does. names is the .git the
// record says, and says the text of the checkout's own.
func linkedCheckout(t *testing.T, main, dir, names, says string) {
	t.Helper()
	record := filepath.Join(main, ".git", "worktrees", filepath.Base(dir))
	writeText(t, filepath.Join(record, "commondir"), "../..\n")
	if names != "" {
		writeText(t, filepath.Join(record, "gitdir"), names+"\n")
	}
	if says == "" {
		says = "gitdir: " + record
	}
	writeText(t, filepath.Join(dir, ".git"), says+"\n")
}

// repositories writes one repository with its checkouts, and two others.
func repositories(t *testing.T, base string) {
	t.Helper()
	at := func(name string) string { return filepath.Join(base, filepath.FromSlash(name)) }
	for _, name := range []string{"repo", "repo/sub/vendor", "foreign"} {
		mainCheckout(t, at(name))
	}
	linkedCheckout(t, at("repo"), at("linked"), at("linked/.git"), "")
	linkedCheckout(t, at("repo"), at("relative"), "../../../../relative/.git", "gitdir: ../repo/.git/worktrees/relative")
	linkedCheckout(t, at("repo"), at("unrecorded"), "", "")
	linkedCheckout(t, at("repo"), at("disguised"), at("disguised/.git"), "gitdir: "+at("foreign/.git"))
	mainCheckout(t, at("linked/sub/other"))
	writeText(t, at("unreadable/.git"), "nothing git writes\n")
}

func search(t *testing.T, root string) (OutsideProgram, error) {
	t.Helper()
	return SearchOutside(t.Context(), searchedTool, os.Getenv("PATH"), root)
}

func searchPath(t *testing.T, dirs ...string) {
	t.Helper()
	t.Setenv("PATH", strings.Join(dirs, string(os.PathListSeparator)))
}

func wantFound(t *testing.T, got OutsideProgram, err error, dir string, path ...string) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
	want, err := os.Stat(filepath.Join(dir, toolFile))
	if err != nil {
		t.Fatal(err)
	}
	if found, err := os.Stat(got.Path); err != nil || !os.SameFile(found, want) {
		t.Errorf("found %s (%v), want the one in %s", got.Path, err, dir)
	}
	if joined := strings.Join(path, string(os.PathListSeparator)); got.SearchPath != joined {
		t.Errorf("the path for what it starts is %q, want %q", got.SearchPath, joined)
	}
}

func TestSearchOutsideGoesOnPastTheRepository(t *testing.T) {
	for _, in := range []string{
		"repo/bin",             // the checkout
		"repo/sub/vendor/bin",  // another repository inside it
		"repo/.git/bin",        // its git directory
		"linked/bin",           // another checkout of the same repository
		"linked/sub/other/bin", // another repository inside that one
		"relative/bin",         // one recorded with relative paths
		"unrecorded/bin",       // one that only says so itself
		"disguised/bin",        // one that says otherwise
		"unreadable/bin",       // nobody knows whose
	} {
		for _, from := range []string{"repo/sub", "linked"} {
			t.Run(in+" from "+from, func(t *testing.T) {
				base := t.TempDir()
				repositories(t, base)
				local, foreign, outside := filepath.Join(base, filepath.FromSlash(in)), filepath.Join(base, "foreign", "bin"), filepath.Join(base, "usr", "bin")
				for _, dir := range []string{local, foreign, outside} {
					writeExecutable(t, filepath.Join(dir, toolFile))
				}
				root := filepath.Join(base, filepath.FromSlash(from))

				searchPath(t, local, outside)
				got, err := search(t, root)
				wantFound(t, got, err, outside, outside)

				// A checkout of another repository is an installation like any other.
				searchPath(t, local, foreign, outside)
				got, err = search(t, root)
				wantFound(t, got, err, foreign, foreign, outside)

				searchPath(t, local)
				if got, err := search(t, root); !errors.Is(err, ErrRepositoryLocal) {
					t.Errorf("found %q (%v)", got.Path, err)
				}
			})
		}
	}
}

// A bare repository has no checkout of its own, and worktrees all the same.
func TestSearchOutsideKnowsTheWorktreesOfABareRepository(t *testing.T) {
	base := t.TempDir()
	at := func(name string) string { return filepath.Join(base, filepath.FromSlash(name)) }
	writeText(t, at("bare.git/HEAD"), "ref: refs/heads/main\n")
	for _, dir := range []string{"bare.git/objects", "bare.git/refs", "bare.git/hooks", "alone"} {
		if err := os.MkdirAll(at(dir), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	for _, name := range []string{"recorded", "unrecorded"} {
		record := at("bare.git/worktrees/" + name)
		writeText(t, filepath.Join(record, "commondir"), "../..\n")
		writeText(t, filepath.Join(at(name), ".git"), "gitdir: "+record+"\n")
	}
	writeText(t, at("bare.git/worktrees/recorded/gitdir"), at("recorded/.git")+"\n")
	for _, dir := range []string{"bare.git/bin", "recorded/bin", "unrecorded/bin", "usr/bin"} {
		writeExecutable(t, filepath.Join(at(dir), toolFile))
	}
	for _, root := range []string{"bare.git", "bare.git/hooks", "recorded"} {
		for _, local := range []string{"bare.git/bin", "recorded/bin", "unrecorded/bin"} {
			searchPath(t, at(local), at("usr/bin"))
			got, err := search(t, at(root))
			wantFound(t, got, err, at("usr/bin"), at("usr/bin"))
		}
	}
	searchPath(t, at("recorded/bin"), at("usr/bin"))
	got, err := search(t, at("alone"))
	wantFound(t, got, err, at("recorded/bin"), at("recorded/bin"), at("usr/bin"))
}

// The git directory of a checkout can lie apart from it, and a submodule's in its
// superproject's.
func TestSearchOutsideFromAGitDirectoryKnowsItsCheckouts(t *testing.T) {
	base := t.TempDir()
	at := func(name string) string { return filepath.Join(base, filepath.FromSlash(name)) }
	gitDir := func(dir string) {
		writeText(t, filepath.Join(dir, "HEAD"), "ref: refs/heads/main\n")
		for _, part := range []string{"objects", "refs"} {
			if err := os.MkdirAll(filepath.Join(dir, part), 0o755); err != nil {
				t.Fatal(err)
			}
		}
	}
	gitDir(at("apart.git"))
	writeText(t, at("apart/.git"), "gitdir: "+at("apart.git")+"\n")
	gitDir(at("super/.git"))
	gitDir(at("super/.git/modules/sub"))
	writeText(t, at("super/sub/.git"), "gitdir: ../.git/modules/sub\n")
	writeText(t, at("super/.git/modules/sub/worktrees/subtree/commondir"), "../..\n")
	writeText(t, at("super/.git/modules/sub/worktrees/subtree/gitdir"), at("subtree/.git")+"\n")
	writeText(t, at("subtree/.git"), "gitdir: "+at("super/.git/modules/sub/worktrees/subtree")+"\n")
	writeExecutable(t, filepath.Join(at("usr/bin"), toolFile))
	for _, ask := range [][2]string{
		{"apart.git", "apart/bin"},
		{"apart", "apart/bin"},
		{"super/.git/modules/sub", "subtree/bin"},
		{"super/.git/modules/sub", "super/sub/bin"},
		{"super/.git/modules/sub", "super/bin"},
		{"super/sub", "subtree/bin"},
	} {
		writeExecutable(t, filepath.Join(at(ask[1]), toolFile))
		searchPath(t, at(ask[1]), at("usr/bin"))
		got, err := search(t, at(ask[0]))
		wantFound(t, got, err, at("usr/bin"), at("usr/bin"))
	}
}

// A folder on the way can be made a link later, so a way through the repository
// is not outside, even where it ends there.
func TestSearchOutsideTakesNoWayThroughTheRepository(t *testing.T) {
	base := t.TempDir()
	at := func(name string) string { return filepath.Join(base, filepath.FromSlash(name)) }
	mainCheckout(t, at("repo"))
	if err := os.MkdirAll(at("repo/scripts/x"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, dir := range []string{"tools", "usr/bin"} {
		writeExecutable(t, filepath.Join(at(dir), toolFile))
	}
	through := at("repo/scripts") + string(filepath.Separator) + filepath.Join("..", "..", "tools")
	searchPath(t, through, at("usr/bin"))
	got, err := search(t, at("repo"))
	wantFound(t, got, err, at("usr/bin"), at("usr/bin"))

	if runtime.GOOS == "windows" {
		return // creating a symlink needs a privilege
	}
	if err := os.MkdirAll(at("links"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("../repo/scripts/x/../../../tools/"+toolFile, filepath.Join(at("links"), toolFile)); err != nil {
		t.Fatal(err)
	}
	searchPath(t, at("links"), at("usr/bin"))
	if first, err := exec.LookPath(searchedTool); err != nil || filepath.Dir(first) != at("links") {
		t.Fatalf("premise: an ordinary search finds %s (%v)", first, err)
	}
	got, err = search(t, at("repo"))
	wantFound(t, got, err, at("usr/bin"), at("usr/bin"))
}

func TestSearchOutsideNeedsARoot(t *testing.T) {
	base := t.TempDir()
	dir := filepath.Join(base, "bin")
	writeExecutable(t, filepath.Join(dir, toolFile))
	if got, err := SearchOutside(t.Context(), searchedTool, dir); err == nil {
		t.Errorf("without a root: %q", got.Path)
	}
	// Everything is in the file system's own top, the working directory included.
	top := filepath.VolumeName(base) + string(filepath.Separator)
	for _, root := range []string{top, ""} {
		t.Chdir(top)
		if got, err := SearchOutside(t.Context(), searchedTool, dir, root); !errors.Is(err, ErrRepositoryLocal) {
			t.Errorf("outside of %q in %s: %q (%v)", root, top, got.Path, err)
		}
	}
}

func TestSearchOutsideWithoutAnAnswerAboutTheRootTrustsNoCheckout(t *testing.T) {
	base := t.TempDir()
	repositories(t, base)
	foreign, outside := filepath.Join(base, "foreign", "bin"), filepath.Join(base, "usr", "bin")
	writeExecutable(t, filepath.Join(foreign, toolFile))
	writeExecutable(t, filepath.Join(outside, toolFile))
	searchPath(t, foreign, outside)
	got, err := search(t, filepath.Join(base, "unreadable"))
	wantFound(t, got, err, outside, outside)
}

func TestSearchOutsideJudgesEveryLink(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("creating a symlink needs a privilege on Windows")
	}
	base := t.TempDir()
	mainCheckout(t, filepath.Join(base, "repo"))
	at := func(parts ...string) string { return filepath.Join(append([]string{base}, parts...)...) }
	for _, dir := range []string{at("repo", "bin"), at("elsewhere"), at("usr", "bin")} {
		writeExecutable(t, filepath.Join(dir, toolFile))
	}
	if err := os.MkdirAll(at("home"), 0o755); err != nil {
		t.Fatal(err)
	}
	for link, target := range map[string]string{
		at("into"):              at("repo", "bin"),
		at("home", toolFile):    filepath.Join("..", "repo", "bin", toolFile),
		at("repo", "out"):       at("elsewhere"),
		at("twice"):             at("repo", "out"),
		at("fine"):              at("usr", "bin"),
		at("repo", "bin", "up"): filepath.Join("..", "..", "elsewhere"),
	} {
		if err := os.Symlink(target, link); err != nil {
			t.Fatal(err)
		}
	}
	for _, dir := range []string{at("into"), at("home"), at("repo", "out"), at("twice"), at("repo", "bin", "up"), at("repo", "bin") + "/../bin"} {
		searchPath(t, dir, at("fine"))
		if first, err := exec.LookPath(searchedTool); err != nil || filepath.Dir(first) != filepath.Clean(dir) {
			t.Fatalf("premise: an ordinary search finds %s (%v), not the one in %s", first, err, dir)
		}
		got, err := search(t, at("repo"))
		wantFound(t, got, err, at("usr", "bin"), at("fine"))
		if got.Path != at("fine", toolFile) {
			t.Errorf("found as %s, not as it is named on PATH", got.Path)
		}
	}
}

func TestSearchOutsideLeavesOutWhatDependsOnTheWorkingFolder(t *testing.T) {
	base := t.TempDir()
	outside := filepath.Join(base, "usr", "bin")
	writeExecutable(t, filepath.Join(outside, toolFile))
	writeExecutable(t, filepath.Join(base, "work", toolFile))
	t.Chdir(filepath.Join(base, "work"))
	searchPath(t, "", ".", filepath.Join("..", "work"), outside, "")
	got, err := search(t, filepath.Join(base, "absent"))
	wantFound(t, got, err, outside, outside)
}

func TestSearchOutsideSaysWhyNothingWasFound(t *testing.T) {
	base := t.TempDir()
	repo := filepath.Join(base, "repo")
	writeExecutable(t, filepath.Join(repo, "bin", toolFile))
	searchPath(t, filepath.Join(repo, "bin"))
	if _, err := search(t, repo); !errors.Is(err, ErrRepositoryLocal) {
		t.Errorf("only one in the repository: %v", err)
	}
	searchPath(t, filepath.Join(base, "absent"))
	if _, err := search(t, repo); !errors.Is(err, exec.ErrNotFound) {
		t.Errorf("none at all: %v", err)
	}
	ctx, cancel := context.WithCancel(t.Context())
	cancel()
	if _, err := SearchOutside(ctx, searchedTool, os.Getenv("PATH"), repo); !errors.Is(err, context.Canceled) {
		t.Errorf("out of time: %v", err)
	}
	for _, name := range []string{"", filepath.Join("bin", searchedTool), ".."} {
		if _, err := SearchOutside(t.Context(), name, filepath.Join(repo, "bin"), base); err == nil {
			t.Errorf("%q was taken for a name", name)
		}
	}
}
