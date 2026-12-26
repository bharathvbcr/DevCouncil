package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// verifyRepo is a repository with one commit, a linked worktree beside it, and
// one of the checkouts Waylode tests landings in.
type verifyRepo struct{ main, linked, pool, checkout string }

func gitIn(t *testing.T, dir string, args ...string) {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(), "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL="+os.DevNull)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
}

func newVerifyRepo(t *testing.T) verifyRepo {
	t.Helper()
	base := longTempDir(t)
	r := verifyRepo{main: filepath.Join(base, "repo"), linked: filepath.Join(base, "linked")}
	r.pool = filepath.Join(r.main, ".git", "gitpulse", "verify-scratch")
	r.checkout = filepath.Join(r.pool, "worktree")
	if err := os.MkdirAll(r.main, 0o755); err != nil {
		t.Fatal(err)
	}
	gitIn(t, r.main, "init", "-q", "-b", "main")
	gitIn(t, r.main, "commit", "-q", "--allow-empty", "-m", "one")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", r.linked)
	if err := os.MkdirAll(r.pool, 0o755); err != nil {
		t.Fatal(err)
	}
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", r.checkout)
	return r
}

func (r verifyRepo) add(path string) []string {
	return []string{"git", "worktree", "add", "--detach", path, hostOID}
}

var verifyCheckoutCommands = [][]string{
	{"git", "read-tree", "--reset", "-u", hostOID},
	{"git", "update-ref", "--no-deref", "HEAD", hostOID},
}

// The two commands that reset such a checkout discard what is in it, so nobody
// else's checkout may be the root they are asked for.
func TestAVerifyCheckoutIsTheOnlyOneThatMayBeReset(t *testing.T) {
	r := newVerifyRepo(t)
	for _, dir := range []string{r.main, r.linked} {
		if err := os.WriteFile(filepath.Join(dir, "unsaved.txt"), []byte("work"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	numbered := filepath.Join(r.pool, "worktree-slot-2")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", numbered)
	misnamed := filepath.Join(r.pool, "worktree-01")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", misnamed)
	beside := filepath.Join(r.main, ".git", "gitpulse", "worktree")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", beside)
	inside := filepath.Join(r.checkout, "sub")
	unregistered := filepath.Join(r.pool, "worktree-3")
	for _, dir := range []string{inside, unregistered} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	for _, argv := range verifyCheckoutCommands {
		for _, root := range []string{r.checkout, numbered} {
			if d, matched := judgeHost(root, argv, hostTask()); !matched || !reachesAllowlist(d) {
				t.Errorf("%q in %s: matched=%v %+v", argv, root, matched, d)
			}
			d := CommandGate{HardRules: true, Root: root}.EvaluateCommand(shellLine(argv), hostTask())
			if !d.Blocked() || d.Severity != Hard {
				t.Errorf("%q in %s, not marked: %+v", argv, root, d)
			}
		}
		for _, root := range []string{r.main, r.linked, misnamed, beside, inside, unregistered,
			r.pool, filepath.Join(r.main, ".git"), r.checkout + "/../worktree", "", "worktree"} {
			if _, matched := judgeHost(root, argv, hostTask()); matched {
				t.Errorf("%q matched with root %s", argv, root)
			}
		}
	}
	// A checkpoint goes back over a person's checkout as before.
	restore := []string{"git", "read-tree", "--reset", "-u", "refs/gitpulse/turns/k/1"}
	for _, root := range []string{r.main, r.linked} {
		if d, matched := judgeHost(root, restore, hostTask()); !matched || !reachesAllowlist(d) {
			t.Errorf("restore in %s: matched=%v %+v", root, matched, d)
		}
	}
}

func TestAVerifyCheckoutMayBeMadeWhereItBelongs(t *testing.T) {
	r := newVerifyRepo(t)
	for _, root := range []string{r.main, r.linked} {
		for _, name := range []string{"worktree", "worktree-1", "worktree-12", "worktree-slot-1", "worktree-slot-7"} {
			if d, matched := judgeHost(root, r.add(filepath.Join(r.pool, name)), hostTask()); !matched || !reachesAllowlist(d) {
				t.Errorf("%s from %s: matched=%v %+v", name, root, matched, d)
			}
		}
		for _, name := range []string{"worktree-0", "worktree-01", "worktree-+1", "worktree--1", "worktree-1000",
			"worktree-slot-0", "worktree-slot-", "worktree-slot-01", "worktree-", "worktree1", "worktree-a", "Worktree",
			"other", "worktree-1/x", "../hooks", "../../hooks", "../verify-scratch-2/worktree", "../races/worktree",
			"../verify-scratch/worktree", "./worktree", "worktree/."} {
			path := r.pool + "/" + name
			if d, _ := judgeHost(root, r.add(path), hostTask()); d.Rule != RuleRestrictedPath || d.Severity != Hard {
				t.Errorf("%s from %s: %+v", name, root, d)
			}
		}
		// Upper case names the same folder on macOS and Windows.
		for _, path := range []string{
			strings.Replace(r.checkout, "verify-scratch", "VERIFY-SCRATCH", 1),
			strings.Replace(r.checkout, "gitpulse", "GitPulse", 1),
			filepath.Join(r.main, ".GIT", "gitpulse", "verify-scratch", "worktree"),
			filepath.Join(r.pool, "WORKTREE"),
		} {
			if path == r.checkout {
				t.Fatalf("%s is the checkout as it is spelled", path)
			}
			if d, _ := judgeHost(root, r.add(path), hostTask()); d.Rule != RuleRestrictedPath {
				t.Errorf("%s: %+v", path, d)
			}
		}
		// Only making one: an existing one is not removed, locked or written.
		for _, argv := range [][]string{
			{"git", "worktree", "remove", "--force", r.checkout},
			{"git", "worktree", "remove", "--", r.checkout},
			{"git", "worktree", "lock", r.checkout},
			{"git", "worktree", "unlock", r.checkout},
		} {
			if d, matched := judgeHost(root, argv, hostTask()); !matched || d.Rule != RuleRestrictedPath {
				t.Errorf("%q: matched=%v %+v", argv, matched, d)
			}
		}
		files := FileGate{Root: root, HardRules: true}
		for _, op := range []dc.Operation{dc.OpCreate, dc.OpModify, dc.OpDelete, dc.OpWrite} {
			if d := files.EvaluateFileChange(filepath.Join(r.checkout, "a.go"), hostTask(), op, false); !d.Blocked() || d.Severity != Hard {
				t.Errorf("a file write (%s) in the checkout from %s: %+v", op, root, d)
			}
		}
		argv := r.add(r.checkout)
		if d := (CommandGate{HardRules: true, Root: root}).EvaluateCommand(shellLine(argv), hostTask()); !d.Blocked() || d.Severity != Hard {
			t.Errorf("not marked: %+v", d)
		}
	}
	// Another repository's is not this one's.
	other := newVerifyRepo(t)
	if d, _ := judgeHost(r.main, r.add(other.checkout), hostTask()); d.Rule != RuleRestrictedPath {
		t.Errorf("another repository's checkout: %+v", d)
	}
}

// A link at any step below the git directory leads somewhere Waylode did not
// choose, wherever it leads.
func TestALinkIsNotAVerifyCheckout(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("creating a symlink needs a privilege on Windows")
	}
	for _, part := range []string{"gitpulse", "gitpulse/verify-scratch", "gitpulse/verify-scratch/worktree"} {
		for _, target := range []string{"outside", "missing", "sibling"} {
			t.Run(part+" to "+target, func(t *testing.T) {
				r := newVerifyRepo(t)
				link := filepath.Join(r.main, ".git", filepath.FromSlash(part))
				to := filepath.Join(filepath.Dir(r.main), "elsewhere")
				if target == "sibling" {
					to = link + "-1"
				}
				if target == "missing" {
					if err := os.RemoveAll(link); err != nil {
						t.Fatal(err)
					}
				} else if err := os.Rename(link, to); err != nil {
					t.Fatal(err)
				}
				if err := os.Symlink(to, link); err != nil {
					t.Fatal(err)
				}
				if d, _ := judgeHost(r.main, r.add(r.checkout), hostTask()); !d.Blocked() || d.Severity != Hard {
					t.Errorf("add: %+v", d)
				}
				for _, argv := range verifyCheckoutCommands {
					if _, matched := judgeHost(r.checkout, argv, hostTask()); matched {
						t.Errorf("%q matched", argv)
					}
				}
			})
		}
	}
}

// Whoever writes a list outranks every exception, whatever the path was
// shortened to before the built-in rules read it.
func TestAForbiddenListOutranksEveryHostPathException(t *testing.T) {
	r := newVerifyRepo(t)
	agent := filepath.Join(r.main, ".claude", "worktrees", "x")
	lane := filepath.Join(r.main, ".gitpulse", "worktrees", "a")
	otherLane := filepath.Join(r.main, ".gitpulse", "worktrees", "b")
	for _, dir := range []string{agent, lane} {
		gitIn(t, r.main, "worktree", "add", "-q", "--detach", dir)
	}
	sibling := filepath.Join(filepath.Dir(r.main), "linked-2")
	tests := []struct {
		name  string
		path  HostPath
		lists []string
		roots []string
	}{
		{"agent worktree", HostPath{Path: agent, Op: dc.OpDelete, Role: HostPathWorktree},
			[]string{".claude/**", ".claude/worktrees/**", ".CLAUDE/**", ".claude/"}, []string{r.main, r.linked, lane}},
		{"verify checkout", HostPath{Path: r.checkout, Op: dc.OpWrite, Role: HostPathVerifyCheckout},
			[]string{".git/**", ".git/gitpulse/**", ".git/gitpulse/verify-scratch/worktree", ".GIT/gitpulse/"}, []string{r.main, r.linked, lane}},
		{"lane, from a lane beside it", HostPath{Path: otherLane, Op: dc.OpWrite, Role: HostPathNewWorktree},
			[]string{".gitpulse/**", ".gitpulse/worktrees/**", ".gitpulse/worktrees/b"}, []string{r.main, r.linked, lane}},
		{"worktree beside the repository", HostPath{Path: sibling, Op: dc.OpWrite, Role: HostPathNewWorktree},
			[]string{"linked-*", "**"}, []string{r.main}},
	}
	for _, tt := range tests {
		for _, root := range tt.roots {
			if d := (FileGate{Root: root, HardRules: true}).EvaluateHostPath(tt.path, hostTask()); d.Blocked() {
				t.Errorf("%s from %s, nothing listed: %+v", tt.name, root, d)
			}
			for _, list := range tt.lists {
				org := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{list}}
				if d := org.EvaluateHostPath(tt.path, hostTask()); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard {
					t.Errorf("%s from %s, organization forbids %s: %+v", tt.name, root, list, d)
				}
				task := &dc.Task{ID: "t", ForbiddenChanges: []string{list}}
				if d := (FileGate{Root: root, HardRules: true}).EvaluateHostPath(tt.path, task); d.Rule != RuleForbiddenChange {
					t.Errorf("%s from %s, task forbids %s: %+v", tt.name, root, list, d)
				}
			}
		}
	}
	// A literal pathspec is judged without its magic, and by its whole name.
	for _, argv := range [][]string{
		{"git", "rm", "-f", "--", ":(literal)infra/live/main.tf"},
		{"git", "clean", "-f", "-d", "-q", "--", ":(literal)infra/live/main.tf"},
		{"git", "restore", "--", ":(literal)infra/live/main.tf"},
		{"git", "hash-object", "-w", "--path=infra/live/main.tf", "--stdin"},
	} {
		files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{"infra/**"}}
		d, shape := CommandGate{HardRules: true, Root: r.main}.EvaluateHostCommand(shellLine(argv), argv, hostTask(),
			func(path HostPath) Decision { return files.EvaluateHostPath(path, hostTask()) })
		if shape == "" || d.Rule != RuleOrgForbiddenChange {
			t.Errorf("%q: shape=%q %+v", argv, shape, d)
		}
	}
}

// The root may itself be in a protected directory. That must not make the rest
// of the directory look ordinary.
func TestARootInAProtectedDirectoryDoesNotUnprotectIt(t *testing.T) {
	r := newVerifyRepo(t)
	agent := filepath.Join(r.main, ".claude", "worktrees", "y")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", agent)
	for _, tt := range []struct{ root, path string }{
		{r.checkout, filepath.Join(r.main, ".git", "hooks")},
		{r.checkout, filepath.Join(r.main, ".git", "gitpulse", "races", "x")},
		{r.checkout, filepath.Join(r.pool, "other")},
		{agent, filepath.Join(r.main, ".claude", "hooks")},
		{agent, filepath.Join(r.main, ".claude", "worktrees")},
		{agent, filepath.Join(r.main, ".git", "hooks")},
		{r.linked, filepath.Join(r.main, ".claude", "hooks")},
		{r.linked, filepath.Join(r.main, ".git", "hooks")},
		{r.main, filepath.Join(newVerifyRepo(t).main, ".git", "hooks")},
	} {
		for _, argv := range [][]string{r.add(tt.path), {"git", "worktree", "remove", "--force", tt.path}, {"git", "worktree", "lock", tt.path}} {
			if d, matched := judgeHost(tt.root, argv, hostTask()); !matched || d.Rule != RuleRestrictedPath {
				t.Errorf("%q from %s: matched=%v %+v", argv, tt.root, matched, d)
			}
		}
	}
	// A directory of the checkout that asks is named from that checkout, wherever
	// it is, and a repository nested in it still has a git directory.
	for _, root := range []string{r.main, r.linked, agent, r.checkout} {
		files := FileGate{Root: root, HardRules: true}
		for _, dir := range []string{"src", "docs/api"} {
			if d := files.EvaluateHostPath(HostPath{Path: dir, Op: dc.OpWrite, Role: HostPathDirectory}, hostTask()); d.Blocked() {
				t.Errorf("%s in %s: %+v", dir, root, d)
			}
		}
		for _, dir := range []string{".git/hooks", "nested/.git/hooks", ".claude/hooks"} {
			if d := files.EvaluateHostPath(HostPath{Path: dir, Op: dc.OpWrite, Role: HostPathDirectory}, hostTask()); !d.Blocked() || d.Severity != Hard {
				t.Errorf("%s in %s: %+v", dir, root, d)
			}
		}
	}
	// What was allowed from there still is.
	for _, path := range []string{filepath.Join(r.main, ".gitpulse", "worktrees", "n"), filepath.Join(filepath.Dir(r.main), "n")} {
		if d, matched := judgeHost(agent, r.add(path), hostTask()); !matched || !reachesAllowlist(d) {
			t.Errorf("%s from an agent worktree: %+v", path, d)
		}
	}
}
