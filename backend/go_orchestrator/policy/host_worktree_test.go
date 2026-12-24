package policy

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func mustWrite(t *testing.T, path, text string) {
	t.Helper()
	if err := os.WriteFile(path, []byte(text), 0o600); err != nil {
		t.Fatal(err)
	}
}

func mustRename(t *testing.T, from, to string) {
	t.Helper()
	if err := os.Rename(from, to); err != nil {
		t.Fatal(err)
	}
}

// refusedBecause is a hard refusal of a marked command that gives reason.
func refusedBecause(t *testing.T, root string, argv []string, reason string) {
	t.Helper()
	d, matched := judgeHost(root, argv, hostTask())
	if !matched || !d.Blocked() || d.Severity != Hard || !strings.Contains(d.Reason, reason) {
		t.Errorf("%q from %s: matched=%v %+v, want a refusal with %q", argv, root, matched, d, reason)
	}
}

func move(from, to string) []string { return []string{"git", "worktree", "move", from, to} }

func repair(paths ...string) []string {
	return append([]string{"git", "worktree", "repair"}, paths...)
}

func TestALinkedWorktreeMayBeMoved(t *testing.T) {
	r := newVerifyRepo(t)
	parent := filepath.Dir(r.linked)
	other := filepath.Join(parent, "other")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", other)
	lane := filepath.Join(r.main, ".claude", "worktrees", "bold-oak")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", lane)
	for _, tt := range []struct{ root, from, to string }{
		{r.main, r.linked, filepath.Join(parent, "moved")},
		{other, r.linked, filepath.Join(parent, "moved")},
		{r.main, r.linked, filepath.Join(r.main, ".gitpulse", "worktrees", "moved")},
		{r.main, lane, filepath.Join(parent, "moved")},
	} {
		allowedHost(t, tt.root, move(tt.from, tt.to))
	}
	// What it allows is what git does.
	moved := filepath.Join(parent, "moved")
	gitIn(t, r.main, move(r.linked, moved)[1:]...)
	allowedHost(t, r.main, move(moved, r.linked))
}

func TestAMoveTakesOnlyALinkedWorktreeOfThisRepository(t *testing.T) {
	r, stranger := newVerifyRepo(t), newVerifyRepo(t)
	base := filepath.Dir(r.main)
	target := filepath.Join(base, "moved")
	plain, separate := filepath.Join(base, "plain"), filepath.Join(base, "separate")
	mustMkdir(t, plain, filepath.Join(r.linked, "sub"))
	gitIn(t, base, "init", "-q", "--separate-git-dir", filepath.Join(base, "separate.git"), separate)
	// A copy of a worktree is not the worktree.
	copied := filepath.Join(base, "copied")
	mustMkdir(t, copied)
	raw, err := os.ReadFile(filepath.Join(r.linked, ".git"))
	if err != nil {
		t.Fatal(err)
	}
	mustWrite(t, filepath.Join(copied, ".git"), string(raw))

	for _, from := range []string{r.main, stranger.main, stranger.linked, plain, separate, copied,
		filepath.Join(r.linked, "sub"), filepath.Join(base, "nowhere"), base, r.checkout, filepath.Join(r.main, ".git")} {
		refusedHard(t, r.main, move(from, target))
	}
	refusedBecause(t, r.main, move(r.main, target), "repository's own directory")
	refusedBecause(t, r.main, move(stranger.linked, target), notALinkedWorktree)
	refusedBecause(t, r.main, move(copied, target), notALinkedWorktree)
	refusedBecause(t, separate, move(separate, target), "repository's own directory")
	if why := newHostRequest(r.linked).moveSourceRefusal(r.main); why != notALinkedWorktree {
		t.Errorf("the main checkout, asked about by itself: %q", why)
	}
	// Not from under the one who asks.
	refusedHard(t, r.linked, move(r.linked, target))
	refusedHard(t, r.linked, move(r.main, target))
	// Nor by a checkout that is itself in a git directory.
	refusedBecause(t, r.checkout, move(r.linked, target), "from inside a git directory")
}

func TestAMoveGoesOnlyWhereAWorktreeMayBeMade(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	mustMkdir(t, filepath.Join(base, "empty"), filepath.Join(base, "secrets"), filepath.Join(r.main, ".claude"))
	mustWrite(t, filepath.Join(base, "file"), "x")
	mustSymlink(t, filepath.Join(r.main, ".git"), filepath.Join(base, "to-git"))
	mustSymlink(t, filepath.Join(base, "gone"), filepath.Join(base, "dangling"))
	mustSymlink(t, filepath.Join(base, "empty"), filepath.Join(base, "to-empty"))

	for _, to := range []string{
		filepath.Join(r.main, ".git", "x"),
		filepath.Join(r.pool, "worktree-2"),
		filepath.Join(r.main, ".claude", "x"),
		filepath.Join(r.main, ".claude", "worktrees", "x"),
		filepath.Join(r.main, ".devcouncil", "x"),
		filepath.Join(base, "secrets", "x"),
		filepath.Join(base, "to-git", "x"),
		filepath.Join(base, "dangling"),
		r.main + "/../moved",
		r.main, base,
	} {
		refusedHard(t, r.main, move(r.linked, to))
		if d, _ := judgeHost(r.main, []string{"git", "worktree", "add", to}, hostTask()); !d.Blocked() || d.Severity != Hard {
			t.Errorf("worktree add takes %s, so this is no example of what both refuse: %+v", to, d)
		}
	}
	// git moves it inside a folder that is there, which is not the place asked about.
	for _, to := range []string{filepath.Join(base, "empty"), filepath.Join(base, "to-empty"), filepath.Join(base, "file"), r.linked} {
		refusedBecause(t, r.main, move(r.linked, to), moveTargetExists)
	}
}

func TestAMoveKeepsTheForbiddenLists(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	free, held := filepath.Join(base, "free"), filepath.Join(base, "infra", "x")
	org := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{filepath.ToSlash(base) + "/infra/**"}}
	for _, tt := range []struct {
		path HostPath
		want bool
	}{
		{HostPath{Path: held, Op: dc.OpWrite, Role: HostPathMoveTarget}, true},
		{HostPath{Path: free, Op: dc.OpWrite, Role: HostPathMoveTarget}, false},
		{HostPath{Path: r.linked, Op: dc.OpWrite, Role: HostPathMovedWorktree}, false},
	} {
		if d := org.EvaluateHostPath(tt.path, nil); (d.Rule == RuleOrgForbiddenChange) != tt.want {
			t.Errorf("%+v: %+v", tt.path, d)
		}
	}
	task := &dc.Task{ID: "t", ForbiddenChanges: []string{filepath.ToSlash(r.linked) + "/**"}}
	for _, argv := range [][]string{move(r.linked, free), repair(r.linked)} {
		if d, _ := judgeHost(r.main, argv, task); d.Rule != RuleForbiddenChange {
			t.Errorf("%q: %+v", argv, d)
		}
	}
}

func TestAWorktreeMovedByHandMayBeRepaired(t *testing.T) {
	r := newVerifyRepo(t)
	byHand := filepath.Join(filepath.Dir(r.linked), "by-hand")
	mustRename(t, r.linked, byHand)
	allowedHost(t, r.main, repair(byHand))
	allowedHost(t, r.main, repair())
	gitIn(t, r.main, repair(byHand)[1:]...)
	allowedHost(t, r.main, repair(byHand))
	allowedHost(t, byHand, repair())

	// A repository that moved without its worktree leaves a `.git` file that
	// says no more than another repository's would.
	main := filepath.Join(filepath.Dir(r.main), "repo-2")
	mustRename(t, r.main, main)
	refusedBecause(t, main, repair(byHand), repairStale)
	refusedBecause(t, main, repair(), repairUnclaimed)
}

// Waylode makes worktrees with relative links, and one that is moved to a folder
// of another depth has a `.git` file that leads nowhere.
func TestAWorktreeWithRelativeLinksMovedByHandMayBeRepaired(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	lane, byHand := filepath.Join(base, "lane"), filepath.Join(base, "deeper", "by", "hand")
	gitIn(t, r.main, "worktree", "add", "-q", "--relative-paths", "--detach", lane)
	mustMkdir(t, filepath.Dir(byHand))
	mustRename(t, lane, byHand)
	if target, ok := gitFileTarget(byHand); !ok || isGitDirectory(target) {
		t.Fatalf("the link still leads to %q", target)
	}
	allowedHost(t, r.main, repair(byHand))
	gitIn(t, r.main, repair(byHand)[1:]...)
	gitIn(t, byHand, "status")
	allowedHost(t, r.main, repair())

	// The same words written for a record of another name.
	mustWrite(t, filepath.Join(byHand, ".git"), "gitdir: ../repo/.git/worktrees/linked\n")
	refusedHard(t, r.main, repair(byHand))
}

// A folder that holds the repository and its worktrees was moved as a whole.
func TestWorktreesMovedWithTheirRepositoryMayBeRepaired(t *testing.T) {
	base, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	before, after := filepath.Join(base, "before"), filepath.Join(base, "after")
	main := filepath.Join(before, "repo")
	mustMkdir(t, main)
	gitIn(t, main, "init", "-q", "-b", "main")
	gitIn(t, main, "commit", "-q", "--allow-empty", "-m", "one")
	gitIn(t, main, "worktree", "add", "-q", "--no-relative-paths", "--detach", filepath.Join(before, "side"))
	mustRename(t, before, after)
	main, side, apart := filepath.Join(after, "repo"), filepath.Join(after, "side"), filepath.Join(after, "x", "side")
	allowedHost(t, main, repair(side))
	// Another repository beside this one, with a worktree of the same name.
	raw, err := os.ReadFile(filepath.Join(side, ".git"))
	if err != nil {
		t.Fatal(err)
	}
	mustWrite(t, filepath.Join(side, ".git"), strings.Replace(string(raw), "/repo/", "/other/", 1))
	refusedBecause(t, main, repair(side), repairStale)
	mustWrite(t, filepath.Join(side, ".git"), string(raw))
	// Moved once more on its own.
	mustMkdir(t, filepath.Dir(apart))
	mustRename(t, side, apart)
	refusedBecause(t, main, repair(apart), repairStale)
	mustRename(t, apart, side)
	gitIn(t, main, repair(side)[1:]...)
	gitIn(t, side, "status")
}

// With no path git repairs the folder it runs in as well.
func TestARepairFromACopyIsNoWayToRepairTheCopy(t *testing.T) {
	r := newVerifyRepo(t)
	copied := filepath.Join(filepath.Dir(r.main), "copied")
	mustMkdir(t, copied)
	raw, err := os.ReadFile(filepath.Join(r.linked, ".git"))
	if err != nil {
		t.Fatal(err)
	}
	mustWrite(t, filepath.Join(copied, ".git"), string(raw))
	refusedBecause(t, copied, repair(), repairReplaces)
	allowedHost(t, r.linked, repair())
	allowedHost(t, r.main, repair())
}

func TestARepairNamesOnlyThisRepositorysWorktrees(t *testing.T) {
	r, stranger := newVerifyRepo(t), newVerifyRepo(t)
	base := filepath.Dir(r.main)
	plain, unknown, posing := filepath.Join(base, "plain"), filepath.Join(base, "unknown"), filepath.Join(base, "posing")
	copied, linking := filepath.Join(base, "copied"), filepath.Join(base, "linking")
	mustMkdir(t, plain, unknown, posing, copied, linking)
	mustWrite(t, filepath.Join(unknown, ".git"), "gitdir: "+filepath.Join(base, "gone", ".git", "worktrees", "nobody")+"\n")
	mustWrite(t, filepath.Join(posing, ".git"), "gitdir: "+filepath.Join(base, "gone", ".git", "worktrees", "linked")+"\n")
	raw, err := os.ReadFile(filepath.Join(r.linked, ".git"))
	if err != nil {
		t.Fatal(err)
	}
	mustWrite(t, filepath.Join(copied, ".git"), string(raw))
	mustSymlink(t, filepath.Join(r.linked, ".git"), filepath.Join(linking, ".git"))

	refusedBecause(t, r.main, repair(stranger.linked), repairsAnother)
	refusedBecause(t, r.main, repair(plain), notRepairable)
	refusedBecause(t, r.main, repair(unknown), notRepairable)
	refusedBecause(t, r.main, repair(linking), notRepairable)
	refusedBecause(t, r.main, repair(filepath.Join(base, "nowhere")), notRepairable)
	refusedBecause(t, r.main, repair(posing), repairReplaces)
	refusedBecause(t, r.main, repair(copied), repairReplaces)
	refusedBecause(t, r.main, repair(r.main), "repository's own directory")
	refusedHard(t, r.main, repair(r.checkout))
	// One is enough, wherever it stands.
	refusedHard(t, r.main, repair(r.linked, stranger.linked))
	refusedHard(t, r.main, repair(stranger.linked, r.linked))
	allowedHost(t, r.main, repair(r.linked))
}

// The main checkout of a submodule, or of a repository whose git directory is
// elsewhere, has a `.git` file like a linked worktree.
func TestAMainCheckoutWithAGitFileMayRunARepair(t *testing.T) {
	base, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	separate, super := filepath.Join(base, "separate"), filepath.Join(base, "super")
	gitIn(t, base, "init", "-q", "--separate-git-dir", filepath.Join(base, "store"), separate)
	gitIn(t, separate, "commit", "-q", "--allow-empty", "-m", "one")
	gitIn(t, base, "init", "-q", super)
	gitIn(t, super, "-c", "protocol.file.allow=always", "submodule", "add", "-q", separate, "sub")
	for main, name := range map[string]string{separate: "store", filepath.Join(super, "sub"): "sub"} {
		lane := filepath.Join(base, "lanes", filepath.Base(main), "lane")
		gitIn(t, main, "worktree", "add", "-q", "--detach", lane)
		allowedHost(t, main, repair())
		allowedHost(t, main, repair(lane))
		allowedHost(t, lane, repair())
		refusedHard(t, main, repair(main))

		// Git goes by the last name in the `.git` file, so it would take this
		// record for the main checkout's own.
		namesake := filepath.Join(base, "lanes", filepath.Base(main), name)
		gitIn(t, main, "worktree", "add", "-q", "--detach", namesake)
		refusedBecause(t, main, repair(), repairTurnsMain)
		allowedHost(t, main, repair(namesake))
		allowedHost(t, namesake, repair())

		file := filepath.Join(main, ".git")
		raw, err := os.ReadFile(file)
		if err != nil {
			t.Fatal(err)
		}
		mustWrite(t, file, "gitdir: "+filepath.Join(base, "nowhere")+"\n")
		refusedHard(t, main, repair())
		mustWrite(t, file, string(raw))
	}
}

// The other repository was moved, so its worktree, where one of ours was, leads
// nowhere. It is still somebody's.
func TestARepairTakesNoWorktreeOfARepositoryThatMoved(t *testing.T) {
	r, stranger := newVerifyRepo(t), newVerifyRepo(t)
	if err := os.RemoveAll(r.linked); err != nil {
		t.Fatal(err)
	}
	gitIn(t, stranger.main, "worktree", "move", stranger.linked, r.linked)
	mustRename(t, stranger.main, stranger.main+"-2")
	refusedBecause(t, r.main, repair(), repairUnclaimed)
	refusedBecause(t, r.main, repair(r.linked), repairStale)
}

// A `.git` file that cannot be followed for certain is not taken for none.
func TestARepairStopsAtAGitFileItCannotRead(t *testing.T) {
	r, stranger := newVerifyRepo(t), newVerifyRepo(t)
	base := filepath.Dir(r.main)
	file := filepath.Join(r.linked, ".git")
	for name, text := range map[string]string{
		"no gitfile": "something else\n", "empty": "", "too long": "gitdir: " + strings.Repeat("x", maxGitMetadataBytes), "no end": "gitdir: \n",
	} {
		mustWrite(t, file, text)
		if d, _ := judgeHost(r.main, repair(), hostTask()); !strings.Contains(d.Reason, repairUnread) || !d.Blocked() {
			t.Errorf("%s: %+v", name, d)
		}
	}
	// Through a link the ".." of a path is another folder than its text says:
	// git finds the other repository's record here.
	record := filepath.Join(stranger.main, ".git", "worktrees", "linked")
	mustMkdir(t, filepath.Join(record, "inner"))
	mustSymlink(t, filepath.Join(record, "inner"), filepath.Join(r.linked, "through"))
	mustWrite(t, file, "gitdir: through/..\n")
	gitIn(t, r.linked, "rev-parse", "--git-dir")
	refusedBecause(t, r.main, repair(), repairUnread)
	refusedHard(t, r.main, repair(r.linked))
	refusedHard(t, r.main, repair(filepath.Join(base, "nowhere")))
}

// A `.git` file that ends in dots names no worktree, whether the folder in front
// of them is there or not, and even where they lead to the worktree's own record.
func TestAGitFileThatEndsInDotsIsNotFollowed(t *testing.T) {
	r := newVerifyRepo(t)
	file := filepath.Join(r.linked, ".git")
	record := filepath.Join(r.main, ".git", "worktrees", "linked")
	mustMkdir(t, filepath.Join(record, "inner"))
	for _, dots := range []string{"/.", "/./", "/inner/..", "/inner/../", "/inner/../.", "/nowhere/..", "/nowhere/..//"} {
		mustWrite(t, file, "gitdir: "+record+dots+"\n")
		refusedBecause(t, r.main, repair(), repairUnread)
		refusedHard(t, r.main, repair(r.linked))
		if root, ok := SameRegisteredWorktree(r.main, r.linked); ok {
			t.Errorf("%s: %s is taken for a worktree", dots, root)
		}
	}
	for _, text := range []string{"gitdir: ..\n", "gitdir: .\n", `gitdir: x\..` + "\n"} {
		mustWrite(t, file, text)
		refusedBecause(t, r.main, repair(), repairUnread)
	}
	// Dots elsewhere, and names that only begin or end with them, are followed.
	for _, text := range []string{record, "../repo/.git/worktrees/linked"} {
		mustWrite(t, file, "gitdir: "+text+"\n")
		allowedHost(t, r.main, repair())
		if _, ok := SameRegisteredWorktree(r.main, r.linked); !ok {
			t.Errorf("%s is not followed", text)
		}
	}
	for _, name := range []string{"...", "x..", "..x", "x."} {
		if _, ok := gitFilePointer("gitdir: /w/" + name + "\n"); !ok {
			t.Errorf("%s is taken for dots", name)
		}
	}
}

// A repair rewrites every worktree on record, so those are asked about too.
func TestARepairTakesNoFolderFromAnotherRepository(t *testing.T) {
	r, stranger := newVerifyRepo(t), newVerifyRepo(t)
	base := filepath.Dir(r.main)
	other := filepath.Join(base, "other")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", other)
	if err := os.RemoveAll(other); err != nil {
		t.Fatal(err)
	}
	allowedHost(t, r.main, repair())
	gitIn(t, stranger.main, "worktree", "add", "-q", "--detach", other)
	refusedBecause(t, r.main, repair(), repairTakes)
	refusedBecause(t, r.linked, repair(), repairTakes)
	refusedBecause(t, r.main, repair(r.linked), repairTakes)
	allowedHost(t, stranger.main, repair())
}

func TestARepairWritesThroughNoLinkAndPastNoUnreadRecord(t *testing.T) {
	r := newVerifyRepo(t)
	record := filepath.Join(r.main, ".git", "worktrees", "linked", "gitdir")
	raw, err := os.ReadFile(record)
	if err != nil {
		t.Fatal(err)
	}
	mustWrite(t, record, "")
	allowedHost(t, r.main, repair())
	mustWrite(t, record, strings.Repeat("x", maxGitMetadataBytes+1))
	refusedBecause(t, r.main, repair(), recordsUnread)
	mustWrite(t, record, string(raw))
	allowedHost(t, r.main, repair())

	notes := filepath.Join(filepath.Dir(r.main), "notes")
	mustWrite(t, notes, "mine")
	if err := os.Remove(filepath.Join(r.linked, ".git")); err != nil {
		t.Fatal(err)
	}
	allowedHost(t, r.main, repair())
	mustSymlink(t, notes, filepath.Join(r.linked, ".git"))
	refusedBecause(t, r.main, repair(), repairFollows)
}

// A folder a repair would rewrite is held to the lists, one it leaves alone is
// not.
func TestARepairKeepsTheForbiddenListForWhatItRewrites(t *testing.T) {
	r := newVerifyRepo(t)
	files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{filepath.ToSlash(r.linked) + "/**"}}
	all := HostPath{Path: r.main, Op: dc.OpWrite, Role: HostPathRecordedWorktrees}
	if d := files.EvaluateHostPath(all, nil); d.Blocked() {
		t.Errorf("a worktree in order: %+v", d)
	}
	if err := os.Remove(filepath.Join(r.linked, ".git")); err != nil {
		t.Fatal(err)
	}
	if d := files.EvaluateHostPath(all, nil); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard {
		t.Errorf("a worktree it rewrites: %+v", d)
	}
}
