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

	// The repository moved too, so the folder's own pointer leads nowhere.
	main := filepath.Join(filepath.Dir(r.main), "repo-2")
	mustRename(t, r.main, main)
	allowedHost(t, main, repair(byHand))
	allowedHost(t, main, repair())
	gitIn(t, main, repair(byHand)[1:]...)
	gitIn(t, byHand, "status")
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
	mustWrite(t, filepath.Join(r.linked, ".git"), "gitdir: "+filepath.Join(filepath.Dir(r.main), "gone")+"\n")
	if d := files.EvaluateHostPath(all, nil); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard {
		t.Errorf("a worktree it rewrites: %+v", d)
	}
}
