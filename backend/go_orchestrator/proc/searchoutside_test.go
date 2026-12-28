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
	linkedCheckout(t, at("repo"), at("unrecorded"), at("moved/.git"), "")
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
	writeText(t, at("bare.git/worktrees/unrecorded/gitdir"), at("moved/.git")+"\n")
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

// The root's own .git names no repository, so its worktrees are not known, and one
// that lost its .git looks like the second folder here. Until now that one counted.
func TestSearchOutsideWithoutAnAnswerAboutTheRootTrustsNoFolderOfTheUser(t *testing.T) {
	base := t.TempDir()
	repositories(t, base)
	foreign, ordinary := filepath.Join(base, "foreign", "bin"), filepath.Join(base, "usr", "bin")
	writeExecutable(t, filepath.Join(foreign, toolFile))
	writeExecutable(t, filepath.Join(ordinary, toolFile))
	searchPath(t, foreign, ordinary)
	got, err := search(t, filepath.Join(base, "unreadable"))
	wantUnread(t, got.Path, err, filepath.Join(base, "unreadable", ".git"))
}

func wantUnread(t *testing.T, got string, err error, record string) {
	t.Helper()
	var unread *WorktreesUnreadError
	if !errors.As(err, &unread) || !errors.Is(err, ErrRepositoryLocal) || errors.Is(err, exec.ErrNotFound) || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("found %q (%v), want a WorktreesUnreadError", got, err)
	}
	want, err := filepath.EvalSymlinks(filepath.Dir(record))
	if err != nil {
		t.Fatal(err)
	}
	if want = filepath.Join(want, filepath.Base(record)); unread.Record != want {
		t.Errorf("the error is about %s, want one about %s", unread.Record, want)
	}
	// A plain repair skips a record that names no worktree, no repair brings back
	// a commondir, and prune deletes the record.
	mend := "`git worktree repair <path of that worktree>`, run by you in a terminal in the main checkout"
	if filepath.Base(record) == "commondir" {
		mend = "a file with the one line `../..`"
	}
	for _, advice := range []string{mend, "only if that worktree is really gone"} {
		if !strings.Contains(unread.Error(), advice) {
			t.Errorf("the error is %q, want one that says %q", unread, advice)
		}
	}
}

// A worktree whose record lost its commondir does not know its repository, so the
// main checkout and the other worktrees are not known either.
func TestSearchOutsideFromAWorktreeThatLostItsRepository(t *testing.T) {
	for name, damage := range map[string]func(t *testing.T, lane, record string){
		"commondir": func(*testing.T, string, string) {},
		"commondir and gitdir": func(t *testing.T, _, record string) {
			change(t, os.Remove(filepath.Join(record, "gitdir")))
		},
		"commondir, and .git is a link": func(t *testing.T, lane, record string) {
			change(t, os.Remove(filepath.Join(lane, ".git")))
			change(t, os.Symlink(record, filepath.Join(lane, ".git")))
		},
		"commondir and gitdir, and .git is a link": func(t *testing.T, lane, record string) {
			change(t, os.Remove(filepath.Join(record, "gitdir")))
			change(t, os.Remove(filepath.Join(lane, ".git")))
			change(t, os.Symlink(record, filepath.Join(lane, ".git")))
		},
	} {
		t.Run(name, func(t *testing.T) {
			repo, lane, record := laneWithProgram(t, toolFile)
			sibling := filepath.Join(filepath.Dir(repo), "sibling")
			linkedCheckout(t, repo, sibling, filepath.Join(sibling, ".git"), "")
			change(t, os.Remove(filepath.Join(sibling, ".git")))
			for _, checkout := range []string{repo, sibling} {
				writeExecutable(t, filepath.Join(checkout, "bin", toolFile))
			}
			change(t, os.Remove(filepath.Join(record, "commondir")))
			damage(t, lane, record)
			for _, checkout := range []string{repo, sibling} {
				searchPath(t, filepath.Join(checkout, "bin"))
				got, err := search(t, lane)
				wantUnread(t, got.Path, err, filepath.Join(record, "commondir"))
			}
		})
	}
}

// What the error advises is tried with git: it has to mend the record, and what
// it says does not help must not.
func TestTheAdviceForADamagedRecordMendsIt(t *testing.T) {
	base := t.TempDir()
	repo, lane, outside := filepath.Join(base, "repo"), filepath.Join(base, "lane"), filepath.Join(base, "outside")
	git := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL="+os.DevNull, "GIT_CONFIG_NOSYSTEM=1")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	change(t, os.Mkdir(repo, 0o755))
	git("init", "-q")
	git("commit", "-q", "--allow-empty", "-m", "first")
	git("worktree", "add", "-q", "--detach", lane)
	record := filepath.Join(repo, ".git", "worktrees", "lane")
	writeExecutable(t, filepath.Join(outside, toolFile))

	gitdir, commondir := filepath.Join(record, "gitdir"), filepath.Join(record, "commondir")
	asks := func(root, unread string) {
		t.Helper()
		t.Setenv("PATH", outside)
		got, err := search(t, root)
		if unread != "" {
			wantUnread(t, got.Path, err, unread)
			return
		}
		wantFound(t, got, err, outside, outside)
	}
	path := os.Getenv("PATH")
	repair := func(args ...string) {
		t.Helper()
		t.Setenv("PATH", path)
		git(append([]string{"worktree", "repair"}, args...)...)
	}
	asks(repo, "")
	change(t, os.WriteFile(gitdir, nil, 0o644))
	asks(repo, gitdir)
	repair()
	asks(repo, gitdir)
	repair(lane)
	asks(repo, "")

	asks(lane, "")
	change(t, os.Remove(commondir))
	asks(lane, commondir)
	repair(lane)
	asks(lane, commondir)
	change(t, os.WriteFile(commondir, []byte("../..\n"), 0o644))
	asks(lane, "")
}

// laneWithProgram is a repository with a worktree that has a program in bin.
func laneWithProgram(t *testing.T, program string) (repo, lane, record string) {
	t.Helper()
	base := t.TempDir()
	repo, lane = filepath.Join(base, "repo"), filepath.Join(base, "lane")
	mainCheckout(t, repo)
	linkedCheckout(t, repo, lane, filepath.Join(lane, ".git"), "")
	writeExecutable(t, filepath.Join(lane, "bin", program))
	return repo, lane, filepath.Join(repo, ".git", "worktrees", "lane")
}

func change(t *testing.T, err error) {
	t.Helper()
	if err != nil {
		t.Fatal(err)
	}
}

// Each of these alone, and all that can come together: the program of a worktree
// is never taken, and the system's always is.
func TestSearchOutsideTakesTheSystemsProgramWhenARecordCannotBeRead(t *testing.T) {
	const program, system = "env", "/usr/bin"
	if _, err := os.Stat(filepath.Join(system, program)); err != nil || !outOfReach(system) {
		t.Skipf("no %s in %s that this user cannot change (%v)", program, system, err)
	}
	damages := map[string]func(t *testing.T, record string){
		"whole": func(*testing.T, string) {},
		"empty": func(t *testing.T, record string) {
			change(t, os.WriteFile(filepath.Join(record, "gitdir"), nil, 0o644))
		},
		"missing": func(t *testing.T, record string) { change(t, os.Remove(filepath.Join(record, "gitdir"))) },
		"not a file": func(t *testing.T, record string) {
			change(t, os.Remove(filepath.Join(record, "gitdir")))
			change(t, os.Mkdir(filepath.Join(record, "gitdir"), 0o755))
		},
		"list unreadable": func(t *testing.T, record string) {
			change(t, os.RemoveAll(filepath.Dir(record)))
			writeText(t, filepath.Dir(record), "")
		},
	}
	for name, damage := range damages {
		for _, lost := range []bool{false, true} {
			for _, first := range []bool{true, false} {
				repo, lane, record := laneWithProgram(t, program)
				damage(t, record)
				if lost {
					change(t, os.Remove(filepath.Join(lane, ".git")))
				}
				dirs := []string{filepath.Join(lane, "bin"), system}
				if !first {
					dirs[0], dirs[1] = dirs[1], dirs[0]
				}
				got, err := SearchOutside(t.Context(), program, strings.Join(dirs, string(os.PathListSeparator)), repo)
				if err != nil || got.Path != filepath.Join(system, program) || got.SearchPath != system {
					t.Errorf("record %s, .git lost %t, worktree first %t: found %q with the path %q (%v)", name, lost, first, got.Path, got.SearchPath, err)
				}
			}
		}
	}
}

func TestSearchOutsideNamesTheRecordItCannotRead(t *testing.T) {
	repo, lane, record := laneWithProgram(t, toolFile)
	gitdir := filepath.Join(record, "gitdir")
	change(t, os.WriteFile(gitdir, nil, 0o644))
	change(t, os.Remove(filepath.Join(lane, ".git")))
	searchPath(t, filepath.Join(lane, "bin"))
	got, err := search(t, repo)
	wantUnread(t, got.Path, err, gitdir)
	found, err := LookPathOutside(searchedTool, repo)
	wantUnread(t, found, err, gitdir)
	found, err = ResolveComponent(searchedTool, repo, Override{})
	wantUnread(t, found, err, gitdir)

	explicit := filepath.Join(lane, "bin", toolFile)
	if found, err = ResolveComponent(searchedTool, repo, Override{Path: explicit, Source: "--tool"}); err != nil || found != explicit {
		t.Errorf("an explicit path: %q (%v)", found, err)
	}
}

// A link in a folder of the user's is the user's choice, wherever it leads.
func TestSearchOutsideTakesNoLinkOfTheUsersWhenARecordCannotBeRead(t *testing.T) {
	const system = "/usr/bin/env"
	if _, err := os.Stat(system); err != nil {
		t.Skip(err)
	}
	repo, _, record := laneWithProgram(t, toolFile)
	gitdir := filepath.Join(record, "gitdir")
	links := filepath.Join(filepath.Dir(repo), "links")
	change(t, os.Mkdir(links, 0o755))
	change(t, os.Symlink(system, filepath.Join(links, "env")))
	change(t, os.Symlink(filepath.Dir(system), filepath.Join(links, "bin")))
	for _, dir := range []string{links, filepath.Join(links, "bin")} {
		if got, err := SearchOutside(t.Context(), "env", dir, repo); err != nil {
			t.Fatalf("with every record whole: %q (%v)", got.Path, err)
		}
	}
	change(t, os.WriteFile(gitdir, nil, 0o644))
	for _, dir := range []string{links, filepath.Join(links, "bin")} {
		got, err := SearchOutside(t.Context(), "env", dir, repo)
		wantUnread(t, got.Path, err, gitdir)
	}
}

// What is no damage leaves the folders of the user in: a worktree that is gone, a
// file among the records, and a record git was still writing or taking away.
func TestSearchOutsideReadsARecordAgainBeforeItCountsAsUnreadable(t *testing.T) {
	wait := waitForRecords
	t.Cleanup(func() { waitForRecords = wait })
	for name, test := range map[string]struct {
		before, meanwhile func(t *testing.T, lane, record string)
		waits             int
	}{
		"gone": {before: func(t *testing.T, lane, _ string) { change(t, os.RemoveAll(lane)) }},
		"stray": {before: func(t *testing.T, _, record string) {
			writeText(t, filepath.Join(filepath.Dir(record), ".DS_Store"), "")
		}},
		"added": {
			before: func(t *testing.T, _, record string) { change(t, os.Remove(filepath.Join(record, "gitdir"))) },
			meanwhile: func(t *testing.T, lane, record string) {
				writeText(t, filepath.Join(record, "gitdir"), filepath.Join(lane, ".git")+"\n")
			},
			waits: 1,
		},
		"taken away": {
			before:    func(t *testing.T, _, record string) { change(t, os.Remove(filepath.Join(record, "gitdir"))) },
			meanwhile: func(t *testing.T, _, record string) { change(t, os.RemoveAll(record)) },
			waits:     1,
		},
	} {
		t.Run(name, func(t *testing.T) {
			repo, lane, record := laneWithProgram(t, toolFile)
			outside := filepath.Join(filepath.Dir(repo), "outside")
			writeExecutable(t, filepath.Join(outside, toolFile))
			test.before(t, lane, record)
			waits := 0
			waitForRecords = func(context.Context) error {
				waits++
				test.meanwhile(t, lane, record)
				return nil
			}
			searchPath(t, filepath.Join(lane, "bin"), outside)
			got, err := search(t, repo)
			wantFound(t, got, err, outside, outside)
			if waits != test.waits {
				t.Errorf("waited %d times, want %d", waits, test.waits)
			}
		})
	}
	waitForRecords = wait
	repo, _, record := laneWithProgram(t, toolFile)
	change(t, os.Remove(filepath.Join(record, "gitdir")))
	ctx, cancel := context.WithTimeout(t.Context(), 1)
	defer cancel()
	if _, err := SearchOutside(ctx, searchedTool, os.Getenv("PATH"), repo); !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("a search that is stopped while it waits: %v", err)
	}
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
