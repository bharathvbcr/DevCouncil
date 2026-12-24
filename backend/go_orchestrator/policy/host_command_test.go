package policy

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

const (
	hostOID  = "0123456789abcdef0123456789abcdef01234567"
	hostOID2 = "89abcdef0123456789abcdef0123456789abcdef"
)

// shellLine renders argv as a host does: a word that needs it goes in single
// quotes, an embedded quote as '\”.
func shellLine(argv []string) string {
	words := make([]string, len(argv))
	for i, word := range argv {
		plain := word != "" && !strings.ContainsFunc(word, func(r rune) bool {
			return !strings.ContainsRune("ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-./=:@%+,", r)
		})
		if plain {
			words[i] = word
			continue
		}
		words[i] = "'" + strings.ReplaceAll(word, "'", `'\''`) + "'"
	}
	return strings.Join(words, " ")
}

func hostRepo(t *testing.T) string {
	t.Helper()
	root := filepath.Join(t.TempDir(), "repo")
	if err := os.MkdirAll(root, 0o755); err != nil {
		t.Fatal(err)
	}
	return root
}

// starName is the name of a file that is a pattern too. Windows allows no `*`
// in one.
func starName() string {
	if runtime.GOOS == "windows" {
		return "a[1].rs"
	}
	return "a*.rs"
}

func hostTask() *dc.Task { return &dc.Task{ID: "host-scope"} }

// judgeHost asks as a host plane does: the ordinary ladder first, the table
// only for a refusal it may stand in for.
func judgeHost(root string, argv []string, task *dc.Task) (Decision, bool) {
	files := FileGate{Root: root, HardRules: true}
	d, shape := CommandGate{HardRules: true, Root: root}.EvaluateHostCommand(
		shellLine(argv), argv, task, func(path HostPath) Decision {
			if path.Role != HostPathWrite {
				return files.EvaluateHostPath(path, task)
			}
			d := files.EvaluateHostPath(path, task)
			if d.Blocked() && d.Severity != Hard && len(task.ForbiddenChanges) == 0 {
				return allow("no scope declared", path.Path, task.ID)
			}
			return d
		})
	return d, shape != ""
}

// reachesAllowlist is the one answer a matched host command gets when nothing
// it touches is refused: the soft allowlist refusal every unlisted command
// gets, which is the host's posture to settle.
func reachesAllowlist(d Decision) bool {
	return d.Rule == RuleCommandNotAllowed && d.Severity == Soft && strings.HasPrefix(d.Reason, "Host command (")
}

func TestHostShapes(t *testing.T) {
	root := hostRepo(t)
	parent := filepath.Dir(root)
	lane := filepath.Join(root, ".gitpulse", "worktrees", "feat-x")
	sibling := filepath.Join(parent, "repo.worktrees", "feat-x")
	scratch := filepath.Join(t.TempDir(), "gitpulse-candidate-1-1")
	repository := newVerifyRepo(t)
	linked := repository.linked

	tests := []struct {
		shape string
		argv  []string
	}{
		{"worktree add", []string{"worktree", "add", "--relative-paths", "-b", "feat/x", lane, "main"}},
		{"worktree add", []string{"worktree", "add", "-b", "feat/x", sibling}},
		{"worktree add", []string{"worktree", "add", sibling, "feature"}},
		{"worktree add", []string{"worktree", "add", "--detach", scratch, hostOID}},
		{"worktree add", []string{"worktree", "add", "--relative-paths", "--no-checkout", "--detach", sibling, hostOID}},
		{"worktree remove", []string{"worktree", "remove", sibling}},
		{"worktree remove", []string{"worktree", "remove", "--", sibling}},
		{"worktree remove", []string{"worktree", "remove", "--", lane}},
		{"worktree remove", []string{"worktree", "remove", "--force", lane}},
		{"worktree remove", []string{"worktree", "remove", "--force", filepath.Join(root, ".claude", "worktrees", "bold-oak")}},
		{"worktree lock", []string{"worktree", "lock", "--reason", "--hold it", sibling}},
		{"worktree lock", []string{"worktree", "lock", sibling}},
		{"worktree unlock", []string{"worktree", "unlock", sibling}},
		{"worktree prune", []string{"worktree", "prune", "--expire", "now"}},
		{"worktree move", []string{"worktree", "move", linked, filepath.Join(filepath.Dir(linked), "moved")}},
		{"worktree move", []string{"worktree", "move", linked, filepath.Join(filepath.Dir(linked), "a b [1]")}},
		{worktreeRepairShape, []string{"worktree", "repair"}},
		{worktreeRepairShape, []string{"worktree", "repair", linked}},
		{worktreeRepairShape, []string{"worktree", "repair", linked, linked}},
		{"sparse checkout", []string{"sparse-checkout", "init", "--cone"}},
		{"sparse checkout", []string{"sparse-checkout", "set", "--cone", "--", "src", "docs/a b"}},
		{"merge preview", []string{"merge-tree", "--write-tree", "--name-only", "--no-messages", "-z", hostOID, hostOID2}},
		{"merge commit", []string{"commit-tree", hostOID, "-p", hostOID, "-m", "Squash"}},
		{"merge commit", []string{"commit-tree", hostOID, "-p", hostOID, "-p", hostOID2, "-m", "Merge 'x'\n\ncosts $5 `x`; rm -rf /"}},
		{"hook list", []string{"hook", "list", "pre-merge-commit"}},
		{"index refresh", []string{"update-index", "-q", "--refresh"}},
		{"checkout advance", []string{"read-tree", "-m", "-u", hostOID, hostOID2}},
		{"ref update", []string{"update-ref", "refs/heads/main", hostOID, hostOID2}},
		{"ref update", []string{"update-ref", "refs/heads/main"}},
		{"ref update", []string{"update-ref", "refs/gitpulse/handoff/h1", hostOID}},
		{"ref update", []string{"update-ref", "refs/heads/pr/7", hostOID, strings.Repeat("0", 40)}},
		{"ref delete", []string{"update-ref", "-d", "refs/gitpulse/pr-open/1"}},
		{"ref delete", []string{"update-ref", "-d", "refs/gitpulse/pr-heads/7-4242-0"}},
		{"ref transaction", []string{"update-ref", "--stdin"}},
		{"tree restore", []string{"read-tree", "--reset", "-u", "refs/gitpulse/turns/k/1"}},
		{"stash", []string{"stash", "create"}},
		{"stash", []string{"stash", "push"}},
		{"stash", []string{"stash", "push", "-u", "--keep-index", "-m", "--wip: $(x)", "--", ":(literal)a.txt", ":(literal)src/b c.rs"}},
		{"stash", []string{"stash", "push", "--staged", "-m", "wip"}},
		{"stash", []string{"stash", "push", "--staged", "-m", "--all: it's $(half) done"}},
		{"stash", []string{"stash", "apply", hostOID}},
		{"stash", []string{"stash", "apply", "--index", hostOID}},
		{"stash", []string{"stash", "pop", "stash@{0}"}},
		{"stash", []string{"stash", "drop", "stash@{12}"}},
		{"stash clear", []string{"update-ref", "--no-deref", "-d", "refs/stash", hostOID}},
		{"stash clear", []string{"update-ref", "--no-deref", "-d", "refs/stash", strings.Repeat("a", 64)}},
		{"stash store", []string{"stash", "store", "-m", "On main: it's $(half) done", hostOID}},
		{"stash store", []string{"stash", "store", "-m", "--quiet", hostOID}},
		{"stash store", []string{"stash", "store", "-m", "", strings.Repeat("a", 64)}},
		{"bisect reset", []string{"bisect", "reset"}},
		{"mailbox action", []string{"am", "--abort"}},
		{"mailbox action", []string{"am", "--continue"}},
		{"mailbox action", []string{"am", "--skip"}},
		{"rebase preview", []string{"replay", "--ref-action=print", "--onto", hostOID, hostOID2 + "..refs/heads/feat/x"}},
		{"rebase preview", []string{"replay", "--ref-action=print", "--onto", strings.Repeat("a", 64), strings.Repeat("b", 64) + "..refs/heads/main"}},
		{"conflict save", []string{"hash-object", "-w", "--path=src/a b.rs", "--stdin"}},
		{"conflict save", []string{"hash-object", "-w", "--no-filters", "--stdin"}},
		{"conflict save", []string{"update-index", "-z", "--index-info"}},
		{"merge tool", []string{"mergetool", "--no-prompt", "--", "a.txt"}},
		{"file restore", []string{"restore", "--source", hostOID + "^", "--", ":(literal)a.txt"}},
		{"file restore", []string{"restore", "--", ":(literal)docs/*.md"}},
		{"file removal", []string{"rm", "-r", "-q", "--", ":(literal)src/a"}},
		{"file removal", []string{"rm", "-f", "--", ":(literal)src/a", ":(literal)-f " + starName()}},
		{"file removal", []string{"clean", "-f", "-d", "-q", "--", ":(literal)src/a"}},
		{"force push", []string{"push", "--force-with-lease", "--force-if-includes", "-u", "origin", "feature"}},
		{"force push", []string{"push", "--force-with-lease", "--force-if-includes", "origin", "fix/main"}},
		{"conflict side", []string{"checkout", "--ours", "--", ":(literal)" + starName(), ":(literal)b c"}},
		{"remote branch delete", []string{"push", "origin", "--delete", "feature"}},
		{"setting", []string{"config", "--local", "pull.rebase", "interactive"}},
		{"setting", []string{"config", "--local", "--unset-all", "user.name"}},
		{"identity", []string{"config", "--local", "user.name", "Ann O'Neil"}},
		{"identity", []string{"config", "--global", "user.email", "ann@example.com"}},
		{"push address", []string{"config", "--unset-all", "remote.origin.pushurl"}},
		{"repository tuning", []string{"config", "--local", "core.fsmonitor", "true"}},
		{"repository tuning", []string{"maintenance", "start"}},
		{"repository tuning", []string{"commit-graph", "write", "--reachable", "--changed-paths"}},
		{verifyCheckoutShape, []string{"read-tree", "--reset", "-u", hostOID}},
		{verifyCheckoutShape, []string{"update-ref", "--no-deref", "HEAD", hostOID}},
		{"submodule", []string{"submodule", "update", "--init"}},
		{"submodule", []string{"submodule", "update", "--init", "--recursive", "--", "sub"}},
		{"submodule", []string{"submodule", "sync", "--", "sub"}},
		{"submodule", []string{"submodule", "deinit", "--force", "--", "sub"}},
		{"lfs pull", []string{"lfs", "pull"}},
	}
	seen := map[string]bool{}
	for _, tt := range tests {
		argv := append([]string{"git"}, tt.argv...)
		t.Run(strings.Join(tt.argv, " "), func(t *testing.T) {
			shape, _, ok := matchHostCommand(argv)
			if !ok || shape != tt.shape {
				t.Fatalf("matched %q (%v), want %q", shape, ok, tt.shape)
			}
			root := root
			switch tt.shape {
			case verifyCheckoutShape:
				root = repository.checkout
			case "worktree move", worktreeRepairShape:
				root = repository.main
			}
			if d, matched := judgeHost(root, argv, hostTask()); !matched || !reachesAllowlist(d) {
				t.Errorf("matched=%v, decision %+v", matched, d)
			}
			// The table is not reachable without being asked for: the ordinary
			// ladder refuses the same line, or judged it before there was one.
			ordinary := CommandGate{HardRules: true, Root: root}.EvaluateCommand(shellLine(argv), hostTask())
			if !ordinary.Blocked() {
				t.Errorf("the ordinary ladder allows this line: %+v", ordinary)
			}
			if strings.Contains(ordinary.Reason, "Host command") {
				t.Errorf("the ordinary ladder read the host table: %+v", ordinary)
			}
			// One word more is another command.
			if shape, _, ok := matchHostCommand(append(slices.Clone(argv), "--extra")); ok {
				t.Errorf("a trailing --extra still matched %q", shape)
			}
			for i, word := range argv {
				if strings.HasPrefix(word, "-") && word != "--" {
					doubled := slices.Insert(slices.Clone(argv), i, word)
					if shape, _, ok := matchHostCommand(doubled); ok && word != "-p" && shape != "worktree lock" {
						t.Errorf("a doubled %s still matched %q", word, shape)
					}
				}
			}
		})
		seen[tt.shape] = true
	}
	for _, shape := range hostShapes {
		if !seen[shape.name] {
			t.Errorf("shape %q has no case here", shape.name)
		}
	}
}

// manyFiles is n literal paths, some holding the characters a pathspec would
// read as a pattern.
func manyFiles(n int) []string {
	out := make([]string, n)
	for i := range out {
		out[i] = fmt.Sprintf(":(literal)src/%d *.rs é 名", i)
	}
	return out
}

// The nearest commands to a shape that must not fit it.
func TestHostShapesRefuseTheirNeighbours(t *testing.T) {
	root := hostRepo(t)
	outside := filepath.Join(filepath.Dir(root), "wt")
	tests := [][]string{
		{"worktree", "add", "--force", outside, "main"},
		{"worktree", "add", "-B", "feat/x", outside},
		{"worktree", "add", "relative/path"},
		{"worktree", "add", "-b", "--force", outside},
		{"worktree", "add", outside, "--upload-pack=sh"},
		{"worktree", "remove", "--force", "--force", outside},
		{"worktree", "remove", "--force", "--", outside},
		{"worktree", "remove", "--", "--force"},
		{"worktree", "remove", "--", outside, outside},
		{"worktree", "remove", "-f", outside},
		{"worktree", "move"},
		{"worktree", "move", outside},
		{"worktree", "move", outside, "relative/path"},
		{"worktree", "move", "relative/path", outside},
		{"worktree", "move", "--force", outside, outside + "2"},
		{"worktree", "move", "-f", outside, outside + "2"},
		{"worktree", "move", "-f", "-f", outside, outside + "2"},
		{"worktree", "move", outside, outside + "2", "--force"},
		{"worktree", "move", "--", outside, outside + "2"},
		{"worktree", "move", "--relative-paths", outside, outside + "2"},
		{"worktree", "move", outside, outside + "2", outside + "3"},
		{"worktree", "mov", outside, outside + "2"},
		{"worktree", "Move", outside, outside + "2"},
		{"worktree", "repair", "relative/path"},
		{"worktree", "repair", "."},
		{"worktree", "repair", "--"},
		{"worktree", "repair", "--", outside},
		{"worktree", "repair", "--relative-paths"},
		{"worktree", "repair", "--no-relative-paths", outside},
		{"worktree", "repair", outside, "--force"},
		{"worktree", "repair", outside, "relative/path"},
		{"worktree", "rep"},
		{"worktree", "prune"},
		{"update-ref", "--no-deref", "-d", "refs/stash"},
		{"update-ref", "--no-deref", "-d", "refs/stash", ""},
		{"update-ref", "--no-deref", "-d", "refs/stash", strings.Repeat("0", 40)},
		{"update-ref", "--no-deref", "-d", "refs/stash", strings.Repeat("0", 64)},
		{"update-ref", "--no-deref", "-d", "refs/stash", hostOID[:12]},
		{"update-ref", "--no-deref", "-d", "refs/stash", hostOID[:39]},
		{"update-ref", "--no-deref", "-d", "refs/stash", hostOID + "0"},
		{"update-ref", "--no-deref", "-d", "refs/stash", strings.Repeat("A", 40)},
		{"update-ref", "--no-deref", "-d", "refs/stash", hostOID + "^1"},
		{"update-ref", "--no-deref", "-d", "refs/stash", " " + hostOID},
		{"update-ref", "--no-deref", "-d", "refs/stash", "stash@{0}"},
		{"update-ref", "--no-deref", "-d", "refs/stash", "refs/stash"},
		{"update-ref", "--no-deref", "-d", "refs/stash", "HEAD"},
		{"update-ref", "--no-deref", "-d", "refs/stash", hostOID, hostOID},
		{"update-ref", "--no-deref", "-d", "refs/stash", "--", hostOID},
		{"update-ref", "--no-deref", "-d", "--", "refs/stash", hostOID},
		{"update-ref", "-d", "--no-deref", "refs/stash", hostOID},
		{"update-ref", "-d", "refs/stash", hostOID},
		{"update-ref", "--no-deref", "--no-deref", "-d", "refs/stash", hostOID},
		{"update-ref", "--deref", "-d", "refs/stash", hostOID},
		{"update-ref", "--no-deref", "-d", "-m", "x", "refs/stash", hostOID},
		{"update-ref", "--no-deref", "-d", "stash", hostOID},
		{"update-ref", "--no-deref", "-d", "refs/Stash", hostOID},
		{"update-ref", "--no-deref", "-d", "refs/stash/x", hostOID},
		{"update-ref", "--no-deref", "-d", "refs//stash", hostOID},
		{"update-ref", "--no-deref", "-d", "refs/heads/main", hostOID},
		{"update-ref", "--no-deref", "-d", "refs/heads/stash", hostOID},
		{"update-ref", "--no-deref", "-d", "refs/tags/v1", hostOID},
		{"update-ref", "--no-deref", "-d", "refs/remotes/origin/main", hostOID},
		{"update-ref", "--no-deref", "-d", "HEAD", hostOID},
		{"update-ref", "-D", "refs/stash", hostOID},
		{"update-ref", "refs/stash", strings.Repeat("0", 40), hostOID},
		{"stash", "clear"},
		{"stash", "clear", "stash@{0}"},
		{"stash", "clear", "--"},
		{"stash", "clear", "-q"},
		{"stash", "clear", "--all"},
		{"stash", "clear", "clear"},
		{"stash", "-q", "clear"},
		{"stash", "cle"},
		{"stash", "Clear"},
		{"stash", "clear "},
		{"stash", "store"},
		{"stash", "store", hostOID},
		{"stash", "store", "-m", "x"},
		{"stash", "store", "-m", hostOID},
		{"stash", "store", hostOID, "-m", "x"},
		{"stash", "store", "-m", "x", hostOID, hostOID},
		{"stash", "store", "-m", "x", "-m", "y", hostOID},
		{"stash", "store", "-m", "x", "--", hostOID},
		{"stash", "store", "-m", "x\x00y", hostOID},
		{"stash", "store", "-mx", hostOID},
		{"stash", "store", "--message", "x", hostOID},
		{"stash", "store", "--message=x", hostOID},
		{"stash", "store", "-q", "-m", "x", hostOID},
		{"stash", "store", "-m", "x", "-q", hostOID},
		{"stash", "store", "-m", "x", hostOID, "-q"},
		{"stash", "store", "--quiet", "-m", "x", hostOID},
		{"stash", "-q", "store", "-m", "x", hostOID},
		{"stash", "store", "-m", "x", hostOID[:12]},
		{"stash", "store", "-m", "x", hostOID[:39]},
		{"stash", "store", "-m", "x", hostOID + "0"},
		{"stash", "store", "-m", "x", strings.Repeat("A", 40)},
		{"stash", "store", "-m", "x", hostOID + "^1"},
		{"stash", "store", "-m", "x", hostOID + "^{commit}"},
		{"stash", "store", "-m", "x", " " + hostOID},
		{"stash", "store", "-m", "x", "HEAD"},
		{"stash", "store", "-m", "x", "main"},
		{"stash", "store", "-m", "x", "refs/heads/main"},
		{"stash", "store", "-m", "x", "refs/gitpulse/stashes/1"},
		{"stash", "store", "-m", "x", "stash@{0}"},
		{"stash", "store", "-m", "x", ""},
		{"stash", "stor", "-m", "x", hostOID},
		{"stash", "Store", "-m", "x", hostOID},
		{"stash", "branch", "x"},
		{"stash", "push", "a.txt"},
		{"stash", "push", "--", "a.txt"},
		{"stash", "push", "--pathspec-from-file=x"},
		{"stash", "push", "--staged"},
		{"stash", "push", "-S", "-m", "x"},
		{"stash", "push", "--stage", "-m", "x"},
		{"stash", "push", "--staged", "-m"},
		{"stash", "push", "--staged", "-mx"},
		{"stash", "push", "--staged", "--message=x"},
		{"stash", "push", "--staged", "--message", "x"},
		{"stash", "push", "--staged", "-m", "x\x00y"},
		{"stash", "push", "--staged", "-m", "x", "-m", "y"},
		{"stash", "push", "-m", "x", "--staged"},
		{"stash", "push", "--staged", "--staged", "-m", "x"},
		{"stash", "push", "--staged", "-u", "-m", "x"},
		{"stash", "push", "-u", "--staged", "-m", "x"},
		{"stash", "push", "--staged", "-a", "-m", "x"},
		{"stash", "push", "--staged", "--keep-index", "-m", "x"},
		{"stash", "push", "--staged", "--no-keep-index", "-m", "x"},
		{"stash", "push", "--staged", "-p", "-m", "x"},
		{"stash", "push", "--staged", "-q", "-m", "x"},
		{"stash", "push", "--staged", "-m", "x", "--"},
		{"stash", "push", "--staged", "-m", "x", "a.txt"},
		{"stash", "push", "--staged", "-m", "x", "--", ":(literal)a.txt"},
		{"stash", "push", "--staged", "-m", "x", "--pathspec-from-file=x"},
		{"stash", "push", "--staged", "--pathspec-from-file=x", "-m", "x"},
		{"stash", "push", "--staged", "-m", "x", "--pathspec-file-nul"},
		{"stash", "--staged", "-m", "x"},
		{"stash", "save", "--staged", "x"},
		{"stash", "pop"},
		{"stash", "pop", "--index", "stash@{0}"},
		{"stash", "drop", "stash@{1 hour ago}"},
		{"update-ref", "HEAD", hostOID},
		{"update-ref", "refs/tags/v1", hostOID},
		{"update-ref", "refs/remotes/origin/main", hostOID},
		{"update-ref", "refs/stash", hostOID},
		{"update-ref", "main", hostOID},
		{"update-ref", "-d", "refs/heads/main"},
		{"update-ref", "-d", "refs/heads/feature"},
		{"update-ref", "--stdin", "-z"},
		{"update-ref", "--create-reflog", "refs/heads/x", hostOID},
		{"update-ref", "refs/heads/x", "HEAD~1"},
		{"symbolic-ref", "HEAD", "refs/heads/x"},
		{"read-tree", "--reset", "-u", "main"},
		{"read-tree", "--reset", "-u", "refs/heads/main"},
		{"read-tree", "--reset", "-u", "HEAD"},
		{"read-tree", "--reset", "-u", "refs/gitpulse/ops/1"},
		{"read-tree", "--reset", "-u", "refs/waylode/handoffs/1"},
		{"read-tree", "--reset", "-u", "refs/gitpulse/turns/"},
		{"read-tree", "--reset", "-u", "refs/gitpulse/turns/../heads/main"},
		{"read-tree", "--index-output=x", hostOID},
		{"read-tree", "HEAD"},
		{"commit-tree", hostOID, "-F", "msg"},
		{"commit-tree", hostOID, "-m", "root commit"},
		{"commit-tree", "HEAD^{tree}", "-p", hostOID, "-m", "x"},
		{"hash-object", "-w", "--stdin"},
		{"hash-object", "-w", "a.txt"},
		{"hash-object", "-w", "--path=", "--stdin"},
		{"update-index", "--assume-unchanged", "a.txt"},
		{"update-index", "--cacheinfo", "100644," + hostOID + ",a.txt"},
		{"update-index", "--no-untracked-cache"},
		{"push", "--force", "origin", "feature"},
		{"push", "-f", "origin", "feature"},
		{"push", "--force-with-lease", "origin", "feature"},
		{"push", "--force-with-lease", "--force-if-includes"},
		{"push", "--force-with-lease", "--force-if-includes", "origin"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "main"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "Master"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "refs/heads/main"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "refs/heads/feature"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "HEAD"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "heads/main"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "Heads/main"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "tags/v1"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "head"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "@"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "x:refs/heads/main"},
		{"push", "origin", "--delete", "HEAD"},
		{"push", "origin", "--delete", "@"},
		{"push", "origin", "--delete", "refs/heads/main"},
		{"push", "origin", "--delete", "heads/main"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "x:main"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "+x"},
		{"push", "--force-with-lease", "--force-if-includes", "ext::sh -c id", "x"},
		{"push", "--force-with-lease", "--force-if-includes", "origin", "a", "b"},
		{"push", "origin", "--delete", "main"},
		{"push", "origin", "--delete", "a", "b"},
		{"push", "origin", ":feature"},
		{"push", "--mirror", "origin"},
		{"push", "--no-verify", "origin", "feature"},
		{"config", "core.hooksPath", "/dev/null"},
		{"config", "--local", "core.hooksPath", "x"},
		{"config", "--local", "core.fsmonitor", "/tmp/evil"},
		{"config", "--local", "core.fsmonitor", "false"},
		{"config", "--global", "pull.rebase", "true"},
		{"config", "--local", "pull.rebase", "maybe"},
		{"config", "--local", "alias.x", "!sh"},
		{"config", "--local", "user.name", "--edit"},
		{"config", "--local", "user.name", "a\nb"},
		{"config", "--local", "user.email", "nobody"},
		{"config", "--local", "--unset-all", "core.hooksPath"},
		{"config", "--unset-all", "remote.origin.url"},
		{"config", "--system", "user.name", "x"},
		{"maintenance", "run"},
		{"maintenance", "register"},
		{"commit-graph", "write"},
		{"submodule", "foreach", "rm -rf ."},
		{"submodule", "update", "--remote"},
		{"submodule", "deinit", "--all"},
		{"submodule", "update", "--init", "--", "--all"},
		{"lfs", "pull", "--include=*"},
		{"lfs", "prune"},
		{"replay", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=update", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action", "print", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--ref-action=update", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--contained", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, "--contained", hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--linearize", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto=" + hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--advance", "x", hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--advance=x", hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--revert", "x", hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--ref", "refs/heads/y", "--onto", hostOID, hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID},
		{"replay", "--ref-action=print", "--onto", "main", hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID[:12], hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/x", hostOID + "..refs/heads/y"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/x", "^refs/heads/y"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "...refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..HEAD"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + ".."},
		{"replay", "--ref-action=print", "--onto", hostOID, "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, "refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, "main..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID[:12] + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, strings.ToUpper(hostOID) + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/x..refs/heads/y"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/x^"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/x~1"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/tags/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/remotes/origin/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/waylode/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/*"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + "..refs/heads/../tags/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, hostOID + ".." + hostOID},
		{"replay", "--ref-action=print", "--onto", hostOID, "--" + hostOID + "..refs/heads/x"},
		{"replay", "--ref-action=print", "--onto", hostOID, "^" + hostOID + "..refs/heads/x"},
		{"am"},
		{"am", "patch.mbox"},
		{"am", "--quit"},
		{"am", "--retry"},
		{"am", "-i", "--continue"},
		{"am", "--continue", "--allow-empty"},
		{"am", "--abort", "--continue"},
		{"am", "--continue", "--continue"},
		{"am", "--continue", "patch.mbox"},
		{"am", "--skip", "--"},
		{"am", "-r"},
		{"am", "--resolved"},
		{"am", "--show-current-patch"},
		{"am", "--cont"},
		{"bisect", "start"},
		{"bisect", "run", "sh"},
		{"mergetool"},
		{"mergetool", "--tool=vimdiff", "--", "a.txt"},
		{"mergetool", "--no-prompt", "--", ":(top)a"},
		{"restore", "--source", "HEAD", "--", ":(literal)a.txt"},
		{"restore", "--", "a.txt"},
		{"restore", "--", ":(literal)a.txt", ":(literal)b.txt"},
		{"restore", "--", "."},
		{"restore", "--", ":/"},
		{"restore", "--staged", "--", ":(literal)a.txt"},
		{"restore", "--worktree", "--", ":(literal)a.txt"},
		{"restore", "--source", hostOID, "--", ":(glob)**"},
		{"restore", "--source", hostOID, "--staged", "--", ":(literal)a.txt"},
		{"rm", "-r", "-f", "--", ":(literal)src"},
		{"rm", "-f", "--", ":(top)src"},
		{"rm", "-f", "--", ":(glob)src/**"},
		{"rm", "-f", "--", ":(literal,icase)src"},
		{"rm", "-f", "--", ":(icase,literal)src"},
		{"rm", "-f", "--", ":(LITERAL)src"},
		{"rm", "-f", "--", ":/src"},
		{"rm", "-f", "--", ":!src"},
		{"rm", "-f", "--", ":^src"},
		{"rm", "-f", "--", ":(literal)a", ":(top)b", ":(literal)c"},
		{"rm", "-f", "--", ":(literal)a", "b"},
		{"rm", "-f", "--", ":(literal)"},
		{"rm", "-f", "--"},
		{"clean", "-f", "-d", "-q", "--", ":(glob)src/**"},
		{"clean", "-f", "-d", "-q", "--", ":/"},
		{"clean", "-f", "-d", "-q", "--", ":(literal,icase)src"},
		{"restore", "--source", hostOID, "--", ":/"},
		{"restore", "--source", hostOID, "--", ":!a"},
		{"restore", "--source", hostOID, "--", ":(literal,icase)a"},
		{"clean", "-f", "-d", "-x", "-q", "--", ":(literal)src"},
		{"sparse-checkout", "disable"},
		{"sparse-checkout", "set", "--no-cone", "--", "src"},
		{"hook", "run", "pre-commit"},
		{"filter-branch"},
		{"reflog", "expire", "--expire=now", "--all"},
		{"gc", "--prune=now"},
		{"-c", "core.hooksPath=/dev/null", "stash", "create"},
		{"-C", outside, "stash", "create"},
		{"--git-dir=x", "stash", "create"},
		{"--no-pager", "stash", "create"},
		{"-c", "alias.x=stash clear", "x"},
		{"-c", "core.logAllRefUpdates=false", "stash", "clear"},
		{"-c", "worktree.useRelativePaths=true", "worktree", "repair"},
		{"-C", outside, "stash", "clear"},
		{"-C", outside, "worktree", "move", outside, outside + "2"},
		{"-C", outside, "worktree", "repair"},
		{"--git-dir=x", "stash", "clear"},
		{"--git-dir", outside, "worktree", "repair"},
		{"--work-tree=x", "worktree", "move", outside, outside + "2"},
		{"--no-pager", "stash", "clear"},
		{"-c", "core.fsync=reference", "update-ref", "--no-deref", "-d", "refs/stash", hostOID},
		{"-C", outside, "update-ref", "--no-deref", "-d", "refs/stash", hostOID},
		{"--git-dir=x", "update-ref", "--no-deref", "-d", "refs/stash", hostOID},
		{"--no-pager", "update-ref", "--no-deref", "-d", "refs/stash", hostOID},
		{"-c", "core.hooksPath=/dev/null", "stash", "push", "--staged", "-m", "x"},
		{"-C", outside, "stash", "push", "--staged", "-m", "x"},
		{"--git-dir=x", "stash", "push", "--staged", "-m", "x"},
		{"--no-pager", "stash", "push", "--staged", "-m", "x"},
		{"-c", "core.hooksPath=/dev/null", "stash", "store", "-m", "x", hostOID},
		{"-C", outside, "stash", "store", "-m", "x", hostOID},
		{"--git-dir=x", "stash", "store", "-m", "x", hostOID},
		{"--no-pager", "stash", "store", "-m", "x", hostOID},
		{"-c", "alias.x=stash store", "x", "-m", "x", hostOID},
		{"clear"},
		{"stash-clear"},
	}
	for _, args := range tests {
		argv := append([]string{"git"}, args...)
		if shape, _, ok := matchHostCommand(argv); ok {
			t.Errorf("%q matched %q", argv, shape)
		}
		if d, matched := judgeHost(root, argv, hostTask()); matched {
			t.Errorf("%q was judged as a host command: %+v", argv, d)
		}
	}
	for _, argv := range [][]string{nil, {}, {"git"}, {"sh", "-c", "git stash create"}, {"/usr/bin/git", "stash", "create"},
		{"env", "git", "stash", "create"}, {"GIT_DIR=x", "git", "stash", "create"}, {"Git", "stash", "create"},
		{"GIT_DIR=x", "git", "stash", "clear"}, {"GIT_COMMON_DIR=x", "git", "worktree", "repair"}, {"env", "GIT_DIR=x", "git", "stash", "clear"},
		{"/usr/bin/git", "stash", "clear"}, {"git.exe", "stash", "clear"}, {"sh", "-c", "git stash clear"},
		{"GIT_DIR=x", "git", "update-ref", "--no-deref", "-d", "refs/stash", hostOID}, {"git.exe", "update-ref", "--no-deref", "-d", "refs/stash", hostOID},
		{"GIT_DIR=x", "git", "stash", "push", "--staged", "-m", "x"}, {"env", "git", "stash", "push", "--staged", "-m", "x"},
		{"GIT_DIR=x", "git", "stash", "store", "-m", "x", hostOID}, {"env", "git", "stash", "store", "-m", "x", hostOID},
		{"/usr/bin/git", "stash", "store", "-m", "x", hostOID}, {"git.exe", "stash", "store", "-m", "x", hostOID}} {
		if shape, _, ok := matchHostCommand(argv); ok {
			t.Errorf("%q matched %q", argv, shape)
		}
	}
}

// The argv is believed only where it is exactly what the line says.
func TestAHostArgvThatIsNotTheLineIsUnmatched(t *testing.T) {
	argv := []string{"git", "stash", "create"}
	gate := CommandGate{HardRules: true, Root: hostRepo(t)}
	for _, line := range []string{
		"git stash clear",
		"git stash create; rm -rf x",
		"git stash create && git stash clear",
		"git stash create\nrm x",
		"git stash create > .env",
		"GIT_DIR=x git stash create",
		"git stash $create",
		"git stash $(echo create)",
		"(git stash create)",
		"git stash",
		"",
	} {
		if d, matched := gate.EvaluateHostCommand(line, argv, hostTask(), nil); matched != "" {
			t.Errorf("%q was judged as %q: %+v", line, argv, d)
		}
	}
	expands := []string{"git", "stash", "push", "-m", "$HOME"}
	if _, matched := gate.EvaluateHostCommand("git stash push -m $HOME", expands, hostTask(), nil); matched != "" {
		t.Error("a word the shell would expand was read as itself")
	}
}

func TestHostCommandPathsKeepTheirRules(t *testing.T) {
	root := hostRepo(t)
	parent := filepath.Dir(root)
	if err := os.MkdirAll(filepath.Join(root, ".git"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Join(root, ".git"), filepath.Join(root, "link")); err != nil {
		t.Fatal(err)
	}
	lanes, other := filepath.Join(root, ".claude", "worktrees"), filepath.Join(parent, "other")
	for _, dir := range []string{lanes, other} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	for link, target := range map[string]string{"to-repo": root, "to-other": other} {
		if err := os.Symlink(target, filepath.Join(lanes, link)); err != nil {
			t.Fatal(err)
		}
	}
	forbidding := &dc.Task{ID: "ft-1", ForbiddenChanges: []string{"locked/**"}}
	planned := &dc.Task{ID: "ft-2", ForbiddenChanges: []string{"locked/**"},
		PlannedFiles: []dc.PlannedFile{{Path: "src/**", AllowedChange: "delete"}}}
	tests := []struct {
		name string
		argv []string
		task *dc.Task
		rule RuleID
	}{
		{"stash a credential", []string{"stash", "push", "--", ":(literal).env"}, nil, RuleSecretPath},
		{"second path is a credential", []string{"stash", "push", "--", ":(literal)a", ":(literal)certs/x.pem"}, nil, RuleSecretPath},
		{"discard a credential", []string{"restore", "--", ":(literal).env"}, nil, RuleSecretPath},
		{"restore a credential", []string{"restore", "--source", hostOID, "--", ":(literal).env"}, nil, RuleSecretPath},
		{"remove a credential", []string{"rm", "-f", "--", ":(literal).npmrc"}, nil, RuleSecretPath},
		{"clean the git directory", []string{"clean", "-f", "-d", "-q", "--", ":(literal).git"}, nil, RuleRestrictedPath},
		{"clean outside", []string{"clean", "-f", "-d", "-q", "--", ":(literal)../x"}, nil, RuleOutsideRoot},
		{"save a credential", []string{"hash-object", "-w", "--path=.env", "--stdin"}, nil, RuleSecretPath},
		{"merge tool on agent settings", []string{"mergetool", "--no-prompt", "--", ".claude/settings.json"}, nil, RuleRestrictedPath},
		{"remove a forbidden file", []string{"rm", "-f", "--", ":(literal)locked/a"}, forbidding, RuleForbiddenChange},
		{"worktree in the git directory", []string{"worktree", "add", filepath.Join(root, ".git", "x")}, nil, RuleRestrictedPath},
		{"worktree through a link", []string{"worktree", "add", filepath.Join(root, "link", "x")}, nil, RuleRestrictedPath},
		{"worktree in agent settings", []string{"worktree", "add", filepath.Join(root, ".claude", "x")}, nil, RuleRestrictedPath},
		{"worktree in a credential folder", []string{"worktree", "add", filepath.Join(parent, "secrets", "x")}, nil, RuleSecretPath},
		{"worktree in a forbidden folder", []string{"worktree", "add", filepath.Join(root, "locked", "x")}, forbidding, RuleForbiddenChange},
		{"remove the repository", []string{"worktree", "remove", "--force", root}, nil, RuleRestrictedPath},
		{"remove what holds it", []string{"worktree", "remove", "--force", parent}, nil, RuleRestrictedPath},
		{"remove agent settings", []string{"worktree", "remove", "--force", filepath.Join(root, ".claude")}, nil, RuleRestrictedPath},
		{"remove past a lane", []string{"worktree", "remove", "--force", root + "/.claude/worktrees/../settings"}, nil, RuleRestrictedPath},
		{"remove a lane's parent", []string{"worktree", "remove", "--force", root + "/.claude/worktrees/a/.."}, nil, RuleRestrictedPath},
		{"remove by way of a lane", []string{"worktree", "remove", "--force", root + "/.claude/worktrees/a/../../../.git"}, nil, RuleRestrictedPath},
		{"remove the lanes' folder", []string{"worktree", "remove", "--force", filepath.Join(root, ".claude", "worktrees")}, nil, RuleRestrictedPath},
		{"remove a lane that links to the repository", []string{"worktree", "remove", "--force", filepath.Join(root, ".claude", "worktrees", "to-repo")}, nil, RuleRestrictedPath},
		{"remove a lane that links elsewhere", []string{"worktree", "remove", "--force", filepath.Join(root, ".claude", "worktrees", "to-other")}, nil, RuleOutsideRoot},
		{"lock a lane that links elsewhere", []string{"worktree", "lock", filepath.Join(root, ".claude", "worktrees", "to-other")}, nil, RuleOutsideRoot},
		{"remove a private key", []string{"rm", "-f", "--", ":(literal)keys/id_rsa"}, nil, RuleSecretPath},
		{"clean a private key", []string{"clean", "-f", "-d", "-q", "--", ":(literal)keys/id_rsa"}, nil, RuleSecretPath},
		{"restore a private key", []string{"restore", "--source", hostOID, "--", ":(literal)keys/id_rsa"}, nil, RuleSecretPath},
		{"one bad path among many", append(append([]string{"rm", "-f", "--"}, manyFiles(200)...), ":(literal).env", ":(literal)z"), nil, RuleSecretPath},
		{"one forbidden path among many", append(append([]string{"rm", "-f", "--"}, manyFiles(200)...), ":(literal)locked/a"), planned, RuleForbiddenChange},
		{"a credential after an unplanned path", []string{"rm", "-f", "--", ":(literal)elsewhere", ":(literal).env"}, planned, RuleSecretPath},
		{"an unplanned path", []string{"rm", "-f", "--", ":(literal)src/a", ":(literal)elsewhere"}, planned, RuleUnplannedScope},
		{"remove below a lane", []string{"worktree", "remove", "--force", filepath.Join(root, ".claude", "worktrees", "a", "b")}, nil, RuleRestrictedPath},
		{"remove the store", []string{"worktree", "remove", "--force", filepath.Join(root, ".devcouncil")}, nil, RuleRestrictedPath},
		{"keep a credential folder", []string{"sparse-checkout", "set", "--cone", "--", "src", "secrets/prod"}, nil, RuleSecretPath},
		{"deinit the git directory", []string{"submodule", "deinit", "--force", "--", ".git/modules"}, nil, RuleRestrictedPath},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			task := tt.task
			if task == nil {
				task = hostTask()
			}
			d, matched := judgeHost(root, append([]string{"git"}, tt.argv...), task)
			if !matched {
				t.Fatal("not a host shape, so the rule under test never ran")
			}
			if !d.Blocked() || d.Rule != tt.rule {
				t.Errorf("got %+v, want a refusal by %s", d, tt.rule)
			}
		})
	}
	gate := CommandGate{HardRules: true, Root: root}
	argv := []string{"git", "rm", "-f", "--", ":(literal)a"}
	if d, matched := gate.EvaluateHostCommand(shellLine(argv), argv, hostTask(), nil); matched == "" || d.Severity != Hard {
		t.Errorf("a path with nobody to judge it: matched=%q %+v", matched, d)
	}
}

// The enterprise list applies to a host command's paths as it does to a write.
func TestHostCommandPathsKeepTheEnterpriseList(t *testing.T) {
	root := hostRepo(t)
	files := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{"infra/**"}}
	for _, path := range []HostPath{
		{Path: "infra/main.tf", Op: dc.OpWrite, Role: HostPathWrite},
		{Path: "infra/main.tf", Op: dc.OpDelete, Role: HostPathWrite},
		{Path: filepath.Join(root, "infra", "wt"), Op: dc.OpWrite, Role: HostPathNewWorktree},
		{Path: filepath.Join(root, "infra", "wt"), Op: dc.OpDelete, Role: HostPathWorktree},
		{Path: "infra/live", Op: dc.OpWrite, Role: HostPathDirectory},
	} {
		if d := files.EvaluateHostPath(path, nil); d.Rule != RuleOrgForbiddenChange {
			t.Errorf("%+v with no task: got %+v", path, d)
		}
		if d := files.EvaluateHostPath(path, hostTask()); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard {
			t.Errorf("%+v: got %+v", path, d)
		}
	}
}

// Lines the host runs that the ordinary rules already leave to the allowlist.
// They need no shape, and this keeps it that way.
func TestTheHostsPlainStagingAndFetchLinesNeedNoShape(t *testing.T) {
	root := hostRepo(t)
	names := []string{"src/a b.rs", "docs/*.md", "nöté/名前.txt", "-dash", "it's"}
	literal := make([]string, len(names))
	for i, name := range names {
		literal[i] = ":(literal)" + name
	}
	many := make([]string, 128)
	for i := range many {
		many[i] = fmt.Sprintf("src/file %d.rs", i)
	}
	for _, argv := range [][]string{
		append([]string{"git", "add", "--"}, literal...),
		append([]string{"git", "add", "--"}, names...),
		append([]string{"git", "rm", "-f", "--"}, names...),
		append([]string{"git", "add", "--"}, many...),
		append([]string{"git", "rm", "-f", "--"}, many[:maxRedirectTargets]...),
		{"git", "fetch", "origin", "refs/heads/main:refs/heads/main"},
		{"git", "fetch", "origin", "refs/heads/feat/x:refs/heads/feat/local"},
	} {
		line := shellLine(argv)
		d := CommandGate{HardRules: true, Root: root}.EvaluateCommand(line, hostTask())
		if d.Rule != RuleCommandNotAllowed || d.Severity != Soft {
			t.Errorf("%.120s: %+v", line, d)
		}
		if shape, _, ok := matchHostCommand(argv); ok {
			t.Errorf("%.120s: matched %q", line, shape)
		}
	}
}

// A shape's paths are the files somebody judged, so none may be a pattern. Git
// takes a worktree path, and `hash-object --path=`, as it is spelled.
func TestAMarkedPathIsNeverAPattern(t *testing.T) {
	root := hostRepo(t)
	for _, pattern := range []string{".e*", "*", "[.]env", ".en?", `\.env`, "src/*.rs", "sub[1]"} {
		for _, argv := range [][]string{
			{"git", "mergetool", "--no-prompt", "--", pattern},
			{"git", "submodule", "update", "--init", "--", pattern},
			{"git", "submodule", "deinit", "--force", "--", pattern},
			{"git", "sparse-checkout", "set", "--cone", "--", pattern},
			{"git", "rm", "-f", "--", pattern},
			{"git", "checkout", "--ours", "--", pattern},
			{"git", "stash", "push", "--", pattern},
			{"git", "restore", "--source", hostOID, "--", pattern},
			{"git", "clean", "-f", "-d", "-q", "--", pattern},
			{"git", "checkout", "--theirs", "--", ":(literal)a.rs", pattern},
		} {
			if shape, _, ok := matchHostCommand(argv); ok {
				t.Errorf("%q fits %q", argv, shape)
			}
		}
	}

	star, question := ":(literal)"+starName(), ":(literal)c?.rs"
	folder := filepath.Join(filepath.Dir(root), "work [2026]", "a*b")
	if runtime.GOOS == "windows" {
		question = ":(literal)c[2].rs"
		folder = `C:\Users\Ann\work [2026]\wt`
	} else {
		folder += `\c`
	}
	for _, argv := range [][]string{
		{"git", "checkout", "--ours", "--", star, ":(literal)b[1].rs", question},
		{"git", "checkout", "--theirs", "--", star},
		{"git", "rm", "-f", "--", star, ":(literal)b"},
		{"git", "stash", "push", "-m", "m", "--", star, ":(literal)b"},
		{"git", "hash-object", "-w", "--path=src/a[1]*.rs", "--stdin"},
		{"git", "worktree", "add", "--detach", folder},
		{"git", "worktree", "remove", folder},
	} {
		if d, matched := judgeHost(root, argv, hostTask()); !matched || !reachesAllowlist(d) {
			t.Errorf("%q: matched=%v, %+v", argv, matched, d)
		}
	}
	for _, argv := range [][]string{
		{"git", "checkout", "--ours", "--", ":(literal)a.rs", ":(literal).env"},
		{"git", "stash", "push", "--", ":(literal)a.rs", ":(literal).env"},
	} {
		if d, _ := judgeHost(root, argv, hostTask()); d.Rule != RuleSecretPath {
			t.Errorf("%q: %+v", argv, d)
		}
	}
}

// A checkout is not a file the plan lists, so having no task refuses nothing.
func TestAWorktreePathNeedsNoTask(t *testing.T) {
	root := hostRepo(t)
	files := FileGate{Root: root, HardRules: true}
	for _, role := range []HostPathRole{HostPathNewWorktree, HostPathWorktree, HostPathDirectory} {
		path := HostPath{Path: filepath.Join(filepath.Dir(root), "wt"), Op: dc.OpWrite, Role: role}
		if d := files.EvaluateHostPath(path, nil); d.Blocked() {
			t.Errorf("role %d: %+v", role, d)
		}
	}
}

// A shape is not an allowlist entry: with nothing listing it, a caller that
// enforces the allowlist still refuses, and one that lists it allows.
func TestAHostCommandStillMeetsTheAllowlist(t *testing.T) {
	argv := []string{"git", "stash", "create"}
	gate := CommandGate{HardRules: true, Root: hostRepo(t)}
	if d, _ := gate.EvaluateHostCommand(shellLine(argv), argv, nil, nil); d.Rule != RuleCommandNoLease {
		t.Errorf("no task: %+v", d)
	}
	if d, _ := gate.EvaluateHostCommand(shellLine(argv), argv, hostTask(), nil); !reachesAllowlist(d) {
		t.Errorf("unlisted: %+v", d)
	}
	listed := &dc.Task{ID: "t", AllowedCommands: []string{"git stash create"}}
	if d, _ := gate.EvaluateHostCommand(shellLine(argv), argv, listed, nil); d.Action != Allow {
		t.Errorf("listed: %+v", d)
	}
}

func TestHostCommandWaivesOnlyFormRules(t *testing.T) {
	for _, rule := range []RuleID{RuleSecretPath, RuleRestrictedPath, RuleOutsideRoot, RuleForbiddenChange,
		RuleOrgForbiddenChange, RuleCommandSubstitution, RuleCommandHeredoc, RuleCommandReparse, RuleCommandSecretRead,
		RuleCommandHarnessOnly, RuleCommandRemotePrMutation, RuleCommandDirectoryChange, RuleCommandOperandUnverifiable,
		RuleCommandProtectedReset, RuleCommandProtectedPush, RuleCommandTooLong, RuleCommandEngineUnavailable,
		RuleCommandNotAllowed, RuleCommandNoLease, RuleNone} {
		if HostCommandMayWaive(rule) {
			t.Errorf("%s may be waived", rule)
		}
	}
}

// No value may be an option, whichever slot it stands in.
func TestNoHostValueMayBeAnOption(t *testing.T) {
	for kind, slot := range hostSlots {
		if kind == "text" || kind == "file" { // see the pattern check below
			continue
		}
		for _, value := range []string{"-", "-f", "--force", "--upload-pack=sh", "", "a\x00b", "a\nb"} {
			if slot.valid(value) {
				t.Errorf("<%s> accepts %q", kind, value)
			}
		}
	}
	for _, shape := range hostShapes {
		words := strings.Fields(shape.pattern)
		for i, word := range words {
			if strings.Contains(word, "<text>") && (i == 0 || (words[i-1] != "-m" && words[i-1] != "--reason")) {
				t.Errorf("%q: <text> does not follow the option it is the value of", shape.pattern)
			}
			if strings.HasPrefix(word, "<file>") {
				t.Errorf("%q: <file> stands alone, where git could read an option", shape.pattern)
			}
		}
	}
}

func FuzzHostCommandNeverMatchesAnUnlistedVerb(f *testing.F) {
	f.Add("git\x1fstash\x1fpush\x1f-m\x1fx")
	f.Add("git\x1fpush\x1forigin\x1f--delete\x1fmain")
	f.Add("git\x1fworktree\x1fremove\x1f--force\x1f/")
	f.Fuzz(func(t *testing.T, joined string) {
		argv := strings.Split(joined, "\x1f")
		_, paths, ok := matchHostCommand(argv)
		if !ok {
			return
		}
		if argv[0] != "git" || strings.HasPrefix(argv[1], "-") {
			t.Fatalf("matched %q", argv)
		}
		if argv[1] == "push" && isProtectedBranchRef(argv[len(argv)-1]) {
			t.Fatalf("a push to a protected branch matched: %q", argv)
		}
		for _, path := range paths {
			if path.Path == "" || strings.HasPrefix(path.Path, "-") {
				t.Fatalf("path %q in %q", path.Path, argv)
			}
		}
	})
}

// Waylode sends the line it shows beside the words it runs. These are the lines
// its render_command writes, pinned on that side by
// an_awkward_word_is_rendered_as_manvi_reads_it_back: change both together.
func TestWaylodesRenderingOfAwkwardWordsReadsBackAsTheSameWords(t *testing.T) {
	tests := []struct{ name, word, rendered string }{
		{"single quote", "it's", `'it'\''s'`},
		{"double quotes", `say "hi"`, `'say "hi"'`},
		{"substitution", "$(id) `id` $HOME", "'$(id) `id` $HOME'"},
		{"newline", "two\nlines", "'two\nlines'"},
		{"backslash", `a\b`, `'a\b'`},
		{"tilde", "~/x", "~/x"},
		{"comment and separator", "#1; rm -rf /", "'#1; rm -rf /'"},
		{"braces", "{a,b}", "'{a,b}'"},
		{"accent", "caf\u00e9", "'caf\u00e9'"},
		{"empty", "", "''"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			line := "git stash push -m " + tt.rendered
			argv := []string{"git", "stash", "push", "-m", tt.word}
			if !sameWords(line, argv) {
				t.Errorf("%q did not read back as %q", line, argv)
			}
			if sameWords(line, append(argv, "x")) {
				t.Errorf("%q matched words it does not hold", line)
			}
		})
	}
}

// What clears the stash list deletes refs/stash itself. The branch stays that a
// refs/stash may point at as a symbolic ref.
func TestClearingTheStashListLeavesABranchBehindIt(t *testing.T) {
	r := newVerifyRepo(t)
	gitIn(t, r.main, "branch", "keep")
	keep, list := filepath.Join(r.main, ".git", "refs", "heads", "keep"), filepath.Join(r.main, ".git", "refs", "stash")
	id, err := os.ReadFile(keep)
	if err != nil {
		t.Fatal(err)
	}
	head := strings.TrimSpace(string(id))
	gitIn(t, r.main, "symbolic-ref", "refs/stash", "refs/heads/keep")
	clearing := []string{"update-ref", "--no-deref", "-d", "refs/stash", head}
	if shape, _, ok := matchHostCommand(append([]string{"git"}, clearing...)); !ok || shape != "stash clear" {
		t.Fatalf("%q is not the line a host may ask for: %q", clearing, shape)
	}
	gitIn(t, r.main, clearing...)
	if now, err := os.ReadFile(keep); err != nil || !slices.Equal(now, id) {
		t.Errorf("the branch behind the list is %q now, was %q: %v", now, id, err)
	}
	if _, err := os.Lstat(list); !errors.Is(err, os.ErrNotExist) {
		t.Errorf("refs/stash is still there: %v", err)
	}
}

// Each of these is believed only as the line it is, on its own.
func TestALineAroundAMarkedCommandIsNotThatCommand(t *testing.T) {
	r := newVerifyRepo(t)
	gate := CommandGate{HardRules: true, Root: r.main}
	for _, argv := range [][]string{
		{"git", "update-ref", "--no-deref", "-d", "refs/stash", hostOID},
		{"git", "stash", "push", "--staged", "-m", "x"},
		{"git", "stash", "store", "-m", "x", hostOID},
		{"git", "worktree", "repair"},
		{"git", "worktree", "move", r.linked, r.linked + "2"},
	} {
		line := shellLine(argv)
		for _, other := range []string{
			"GIT_DIR=/x " + line,
			"GIT_COMMON_DIR=/x " + line,
			"GIT_WORK_TREE=/x " + line,
			"GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/x " + line,
			"env GIT_DIR=/x " + line,
			"git -c core.hooksPath=/x " + strings.TrimPrefix(line, "git "),
			"cd /x && " + line,
			line + "; " + line,
			line + " && git stash drop",
			line + " | cat",
			line + " > out",
			line + " &",
			line + " --force",
			line + " $X",
			"(" + line + ")",
			"$(" + line + ")",
			"sh -c '" + line + "'",
			"command " + line,
		} {
			if d, shape := gate.EvaluateHostCommand(other, argv, hostTask(), nil); shape != "" {
				t.Errorf("%q was judged as %q: %+v", other, argv, d)
			}
			if d := gate.EvaluateCommand(other, hostTask()); !d.Blocked() {
				t.Errorf("%q is allowed with no mark: %+v", other, d)
			}
		}
		d := gate.EvaluateCommand(line, hostTask())
		if d.Severity != Hard || !HostCommandMayWaive(d.Rule) {
			t.Errorf("%q with no mark: %+v, want a hard refusal a shape may stand in for", line, d)
		}
	}
}

// The table lets a host delete the stash ref because the line names what the ref
// must hold: git compares it under the lock of the ref. An id of zeros compares
// nothing, which is why the table refuses it.
func TestADeleteThatNamesAnIDIsOnlyDoneWhileItIsThere(t *testing.T) {
	r := newVerifyRepo(t)
	run := func(args ...string) (string, error) {
		cmd := exec.Command("git", args...)
		cmd.Dir = r.main
		cmd.Env = append(os.Environ(), "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL="+os.DevNull)
		text, err := cmd.Output()
		return strings.TrimSpace(string(text)), err
	}
	head, err := run("rev-parse", "HEAD")
	if err != nil {
		t.Fatal(err)
	}
	const ref = "refs/keep/one"
	for _, tt := range []struct {
		id      string
		deletes bool
	}{
		{hostOID, false},
		{head, true},
		{strings.Repeat("0", 40), true},
	} {
		if _, err := run("update-ref", ref, head); err != nil {
			t.Fatal(err)
		}
		_, err := run("update-ref", "-d", ref, tt.id)
		_, missing := run("rev-parse", "--verify", "--quiet", ref)
		if (err == nil) != tt.deletes || (missing != nil) != tt.deletes {
			t.Errorf("a delete that names %s: %v, gone: %v, want it done: %v", tt.id, err, missing != nil, tt.deletes)
		}
	}
}

// The table lets a host store an entry because git then only adds one: the
// entries already there keep their commits, messages and order, and neither the
// checkout nor HEAD changes.
func TestStoringAStashEntryOnlyAddsOne(t *testing.T) {
	r := newVerifyRepo(t)
	out := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", args...)
		cmd.Dir = r.main
		cmd.Env = append(os.Environ(), "GIT_CONFIG_NOSYSTEM=1", "GIT_CONFIG_GLOBAL="+os.DevNull,
			"GIT_AUTHOR_NAME=t", "GIT_AUTHOR_EMAIL=t@example.invalid", "GIT_COMMITTER_NAME=t", "GIT_COMMITTER_EMAIL=t@example.invalid")
		text, err := cmd.Output()
		if err != nil {
			t.Fatalf("git %q: %v", args, err)
		}
		return strings.TrimSpace(string(text))
	}
	file := filepath.Join(r.main, "a")
	write := func(text string) {
		t.Helper()
		if err := os.WriteFile(file, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("one")
	out("add", "a")
	out("commit", "-q", "-m", "two")
	head := out("rev-parse", "HEAD")
	gate := CommandGate{HardRules: true, Root: r.main}
	before := ""
	for _, text := range []string{"first", "second", "third"} {
		write(text)
		entry := out("stash", "create", text)
		write("one")
		argv := []string{"git", "stash", "store", "-m", "On main: it's " + text, entry}
		if d, shape := gate.EvaluateHostCommand(shellLine(argv), argv, hostTask(), nil); shape != "stash store" || d.Severity == Hard {
			t.Fatalf("%q was judged as %q: %+v", argv, shape, d)
		}
		out(argv[1:]...)
		want := entry + " On main: it's " + text
		if before != "" {
			want += "\n" + before
		}
		if got := out("stash", "list", "--format=%H %gs"); got != want {
			t.Fatalf("the list is\n%s\nwant\n%s", got, want)
		}
		before = want
	}
	if out("rev-parse", "HEAD") != head || out("status", "--porcelain", "--untracked-files=no") != "" {
		t.Error("storing an entry changed the checkout")
	}
}
