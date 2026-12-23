package policy

import (
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strconv"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func mustMkdir(t *testing.T, dirs ...string) {
	t.Helper()
	for _, dir := range dirs {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
}

func mustSymlink(t *testing.T, target, link string) {
	t.Helper()
	if runtime.GOOS == "windows" {
		t.Skip("creating a symlink needs a privilege on Windows")
	}
	if err := os.Symlink(target, link); err != nil {
		t.Fatal(err)
	}
}

// refusedHard fails unless argv fits a shape and is refused with no way round.
func refusedHard(t *testing.T, root string, argv []string) {
	t.Helper()
	if d, matched := judgeHost(root, argv, hostTask()); !matched || !d.Blocked() || d.Severity != Hard {
		t.Errorf("%q from %s: matched=%v %+v", argv, root, matched, d)
	}
}

func allowedHost(t *testing.T, root string, argv []string) {
	t.Helper()
	if d, matched := judgeHost(root, argv, hostTask()); !matched || !reachesAllowlist(d) {
		t.Errorf("%q from %s: matched=%v %+v", argv, root, matched, d)
	}
}

// Every path a host names is the path itself.
func TestAHostPathHasNoDotComponent(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	mustMkdir(t, filepath.Join(r.main, "src"), filepath.Join(base, "side"))
	link := filepath.Join(base, "side", "lnk")
	mustSymlink(t, filepath.Join(r.main, "src"), link)
	for _, path := range []string{
		link + "/../.claude", link + "/../.git/hooks", base + "/side/../plain", base + "/./plain", base + "/plain/.", base + "/plain/..",
	} {
		refusedHard(t, r.main, r.add(path))
		refusedHard(t, r.main, []string{"git", "worktree", "remove", "--force", path})
		refusedHard(t, r.main, []string{"git", "worktree", "remove", "--", path})
		refusedHard(t, r.main, []string{"git", "worktree", "lock", path})
		refusedHard(t, r.main, []string{"git", "worktree", "unlock", path})
	}
	for _, name := range []string{"src/../a", "./a", "src/./a", ".."} {
		for _, argv := range [][]string{
			{"git", "sparse-checkout", "set", "--cone", "--", name},
			{"git", "restore", "--", ":(literal)" + name},
			{"git", "rm", "-f", "--", ":(literal)" + name},
			{"git", "clean", "-f", "-d", "-q", "--", ":(literal)" + name},
			{"git", "checkout", "--ours", "--", ":(literal)" + name},
			{"git", "stash", "push", "--", ":(literal)" + name},
			{"git", "hash-object", "-w", "--path=" + name, "--stdin"},
			{"git", "mergetool", "--no-prompt", "--", name},
			{"git", "submodule", "deinit", "--force", "--", name},
		} {
			refusedHard(t, r.main, argv)
		}
	}
	// Dots that are part of a name are not a component.
	allowedHost(t, r.main, r.add(filepath.Join(base, "v1..v2")))
}

// Where a path leads is read from the disk, link by link.
func TestAHostPathIsJudgedWhereItLeads(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	mustMkdir(t, filepath.Join(r.main, ".claude"), filepath.Join(base, "side"), filepath.Join(r.main, ".gitpulse"))
	mustSymlink(t, filepath.Join(r.main, ".claude"), filepath.Join(r.main, ".gitpulse", "worktrees"))
	mustSymlink(t, r.main, filepath.Join(base, "side", "repo"))
	mustSymlink(t, filepath.Join(base, "nowhere"), filepath.Join(base, "side", "gone"))
	mustSymlink(t, filepath.Join(base, "side", "b"), filepath.Join(base, "side", "a"))
	mustSymlink(t, filepath.Join(base, "side", "a"), filepath.Join(base, "side", "b"))
	for _, path := range []string{
		filepath.Join(r.main, ".gitpulse", "worktrees", "lane"),
		filepath.Join(base, "side", "repo", ".claude", "x"),
		filepath.Join(base, "side", "repo", ".git", "x"),
		filepath.Join(base, "side", "repo"),
		filepath.Join(base, "side", "gone"),
		filepath.Join(base, "side", "gone", "x"),
		filepath.Join(base, "side", "a", "x"),
	} {
		refusedHard(t, r.main, r.add(path))
		refusedHard(t, r.linked, r.add(path))
	}
	allowedHost(t, r.main, r.add(filepath.Join(base, "side", "plain")))
}

// A git directory is recognized by what is in it, whatever it is called and
// whoever's it is.
func TestNoHostPathIsInAGitDirectory(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	other := newVerifyRepo(t)
	bare := filepath.Join(base, "server")
	gitIn(t, base, "init", "-q", "--bare", bare)
	gitIn(t, base, "init", "-q", "--bare", filepath.Join(base, "x.git"))
	separate := filepath.Join(base, "sep")
	gitIn(t, base, "init", "-q", "--separate-git-dir", filepath.Join(base, "sepdata"), separate)
	super := filepath.Join(base, "super")
	gitIn(t, base, "init", "-q", "-b", "main", super)
	gitIn(t, super, "-c", "protocol.file.allow=always", "submodule", "add", "-q", r.main, "sub")
	mustMkdir(t, filepath.Join(base, "plain"))

	paths := []string{
		filepath.Join(bare, "hooks"), filepath.Join(bare, "hooks", "deep", "er"), bare,
		filepath.Join(base, "x.git", "hooks"), filepath.Join(base, "sepdata", "hooks2"),
		filepath.Join(super, ".git", "modules", "sub", "hooks2"), filepath.Join(super, ".git", "new"),
		filepath.Join(other.main, ".git", "hooks2"), filepath.Join(other.main, ".git", "worktrees", "linked", "x"),
		filepath.Join(base, "plain", ".git"), filepath.Join(base, "plain", ".GIT", "hooks"),
	}
	if runtime.GOOS != "windows" {
		mustMkdir(t, filepath.Join(base, "viaLink"))
		mustSymlink(t, filepath.Join(base, "sepdata"), filepath.Join(base, "viaLink", ".git"))
		paths = append(paths, filepath.Join(base, "viaLink", ".git", "hooks2"), filepath.Join(base, "viaLink", ".claude", "x"))
	}
	for _, root := range []string{r.main, r.linked, r.checkout, separate, filepath.Join(super, "sub")} {
		for _, path := range paths {
			refusedHard(t, root, r.add(path))
			refusedHard(t, root, []string{"git", "worktree", "remove", "--force", path})
		}
	}
	// Asked from inside a git directory, no worktree is made anywhere.
	for _, root := range []string{filepath.Join(r.main, ".git"), filepath.Join(base, "sepdata"), r.checkout,
		filepath.Join(super, ".git", "modules", "sub")} {
		refusedHard(t, root, r.add(filepath.Join(base, "beside")))
		refusedHard(t, root, r.add(filepath.Join(root, "hooks2")))
	}
	for _, root := range []string{r.main, r.linked, separate, filepath.Join(super, "sub")} {
		allowedHost(t, root, r.add(filepath.Join(base, "beside")))
	}
}

// A bare repository keeps its worktrees beside git's own files. They are
// ordinary checkouts; git's names, and Waylode's, stay closed.
func TestAWorktreeMayBeKeptInABareRepository(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	bare := filepath.Join(base, "proj.git")
	gitIn(t, base, "clone", "-q", "--bare", r.main, bare)
	main, feat := filepath.Join(bare, "main"), filepath.Join(bare, "feat")
	gitIn(t, bare, "worktree", "add", "-q", main, "main")
	gitIn(t, bare, "worktree", "add", "-q", "-b", "feat", feat)
	gitIn(t, r.main, "worktree", "add", "-q", "-b", "other", filepath.Join(base, "other"))
	for _, root := range []string{bare, main, feat, filepath.Join(base, "other")} {
		for _, name := range []string{"new", "fix/a", "ahead", "header", "information"} {
			allowedHost(t, root, r.add(filepath.Join(bare, name)))
			allowedHost(t, root, []string{"git", "worktree", "add", "--relative-paths", "-b", "x", filepath.Join(bare, name), "main"})
		}
		if root != feat { // no checkout locks itself, in any repository
			allowedHost(t, root, []string{"git", "worktree", "lock", feat})
			allowedHost(t, root, []string{"git", "worktree", "unlock", feat})
		}
		for _, name := range []string{"hooks", "Hooks", "hooks/x", "objects/x", "refs/x", "info", "logs", "worktrees/x", "modules/x",
			"HEAD", "head", "ORIG_HEAD", "config", "config.worktree", "config.lock", "packed-refs", "index", "branches", "lfs", "description",
			"gitpulse", "GitPulse/x", "gitpulse/verify-scratch/other", "ho\u200doks", "main/.claude", "main/.git", "main/.git/x", ""} {
			refusedHard(t, root, r.add(filepath.Join(bare, name)))
			refusedHard(t, root, []string{"git", "worktree", "remove", "--force", filepath.Join(bare, name)})
		}
	}
	for _, root := range []string{bare, main, filepath.Join(base, "other")} {
		allowedHost(t, root, []string{"git", "worktree", "remove", "--force", feat})
	}
	// Landings are tested in its own pool.
	pool := filepath.Join(bare, "gitpulse", "verify-scratch", "worktree")
	for _, root := range []string{bare, main, feat} {
		allowedHost(t, root, r.add(pool))
	}
	refusedHard(t, filepath.Join(base, "other"), r.add(pool))
	mustMkdir(t, filepath.Dir(pool))
	gitIn(t, main, "worktree", "add", "-q", "--detach", pool)
	for _, argv := range verifyCheckoutCommands {
		allowedHost(t, pool, argv)
		for _, root := range []string{bare, main, feat} {
			if _, matched := judgeHost(root, argv, hostTask()); matched {
				t.Errorf("%q matched in %s", argv, root)
			}
		}
	}
	refusedHard(t, pool, r.add(filepath.Join(bare, "new")))
	// Only a repository that says so is one.
	for _, config := range []string{"[core]\n\tbare = false\n", "[core]\n\tbare = true\n[core]\n\tbare = no\n", "[other]\n\tbare = true\n", "# [core] bare = true\n", ""} {
		if err := os.WriteFile(filepath.Join(bare, "config"), []byte(config), 0o600); err != nil {
			t.Fatal(err)
		}
		refusedHard(t, r.main, r.add(filepath.Join(bare, "new")))
	}
}

// A path is judged where it is written as well as where it leads.
func TestAHostPathIsJudgedWhereItIsWritten(t *testing.T) {
	r, other := newVerifyRepo(t), newVerifyRepo(t)
	base := filepath.Dir(r.main)
	mustMkdir(t, filepath.Join(base, "settings"), filepath.Join(base, "scripts"), filepath.Join(base, "way"))
	for _, repo := range []string{r.main, other.main} {
		mustSymlink(t, filepath.Join(base, "settings"), filepath.Join(repo, ".claude"))
		if err := os.RemoveAll(filepath.Join(repo, ".git", "hooks")); err != nil {
			t.Fatal(err)
		}
		mustSymlink(t, filepath.Join(base, "scripts"), filepath.Join(repo, ".git", "hooks"))
	}
	// A link to a protected place that is itself a link.
	mustSymlink(t, filepath.Join(r.main, ".claude"), filepath.Join(base, "way", "first"))
	mustSymlink(t, filepath.Join("..", "way", "first"), filepath.Join(base, "way", "second"))
	for _, root := range []string{r.main, r.linked, other.linked} {
		for _, path := range []string{
			filepath.Join(r.main, ".claude", "commands"), filepath.Join(other.main, ".claude", "commands"),
			filepath.Join(r.main, ".git", "hooks", "x"), filepath.Join(other.main, ".git", "hooks", "x"),
			filepath.Join(base, "way", "first", "x"), filepath.Join(base, "way", "second", "x"),
		} {
			refusedHard(t, root, r.add(path))
			refusedHard(t, root, []string{"git", "worktree", "remove", "--force", path})
		}
		allowedHost(t, root, r.add(filepath.Join(base, "way", "x")))
		allowedHost(t, root, r.add(filepath.Join(base, "settings", "x")))
	}
}

// Another checkout's protected directories are protected too, and the same
// directory under another spelling is the same directory.
func TestAHostPathIsNamedFromEveryCheckoutItIsIn(t *testing.T) {
	r, other := newVerifyRepo(t), newVerifyRepo(t)
	base := filepath.Dir(r.main)
	nested := filepath.Join(r.main, "vendor", "nested")
	gitIn(t, base, "init", "-q", nested)
	for _, root := range []string{r.main, r.linked, r.checkout} {
		for _, repo := range []string{r.main, other.main, nested, r.linked} {
			refusedHard(t, root, []string{"git", "worktree", "remove", "--force", filepath.Join(repo, ".claude", "hooks")})
		}
	}
	upper := filepath.Join(base, "REPO")
	if _, err := os.Stat(upper); err != nil {
		t.Skip("this file system tells case apart")
	}
	for _, root := range []string{r.main, r.linked, upper} {
		for _, name := range []string{"", ".claude/x", ".Claude/x", ".git/hooks2", ".GIT/hooks2", ".env"} {
			refusedHard(t, root, r.add(filepath.Join(upper, name)))
		}
	}
}

// The one place in the git directory takes the one command Waylode runs there.
func TestAVerifyCheckoutIsMadeByOneExactCommand(t *testing.T) {
	r := newVerifyRepo(t)
	path := filepath.Join(r.pool, "worktree-1")
	allowedHost(t, r.main, r.add(path))
	allowedHost(t, r.linked, r.add(path))
	for _, args := range [][]string{
		{"-b", "feat", path, hostOID}, {"-b", "feat", path}, {path, hostOID}, {path}, {"--detach", path},
		{"--detach", path, "main"}, {"--detach", path, "HEAD"}, {"--detach", path, "refs/heads/main"},
		{"--no-checkout", "--detach", path, hostOID}, {"--relative-paths", "--detach", path, hostOID},
		{"--relative-paths", "--no-checkout", "--detach", path, hostOID},
	} {
		refusedHard(t, r.main, append([]string{"git", "worktree", "add"}, args...))
		refusedHard(t, r.linked, append([]string{"git", "worktree", "add"}, args...))
	}
	// The role is not an answer by itself.
	for _, elsewhere := range []string{filepath.Join(r.main, ".git", "hooks2"), filepath.Join(filepath.Dir(r.main), "x")} {
		judged := FileGate{Root: r.main, HardRules: true}.EvaluateHostPath(
			HostPath{Path: elsewhere, Op: dc.OpWrite, Role: HostPathVerifyCheckout}, hostTask())
		if !judged.Blocked() || judged.Severity != Hard {
			t.Errorf("%s: %+v", elsewhere, judged)
		}
	}
}

// A submodule, and a repository whose git directory is elsewhere, test their
// landings in their own.
func TestAVerifyCheckoutBelongsToTheRepositorysOwnGitDirectory(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	super := filepath.Join(base, "super")
	gitIn(t, base, "init", "-q", "-b", "main", super)
	gitIn(t, super, "-c", "protocol.file.allow=always", "submodule", "add", "-q", r.main, "sub")
	separate := filepath.Join(base, "sep")
	gitIn(t, base, "clone", "-q", "--separate-git-dir", filepath.Join(base, "sepdata"), r.main, separate)
	for _, tt := range []struct{ root, common string }{
		{filepath.Join(super, "sub"), filepath.Join(super, ".git", "modules", "sub")},
		{separate, filepath.Join(base, "sepdata")},
	} {
		checkout := filepath.Join(tt.common, "gitpulse", "verify-scratch", "worktree")
		allowedHost(t, tt.root, r.add(checkout))
		mustMkdir(t, filepath.Dir(checkout))
		gitIn(t, tt.root, "worktree", "add", "-q", "--detach", checkout)
		for _, argv := range verifyCheckoutCommands {
			allowedHost(t, checkout, argv)
			if _, matched := judgeHost(tt.root, argv, hostTask()); matched {
				t.Errorf("%q matched in %s", argv, tt.root)
			}
		}
		refusedHard(t, tt.root, r.add(filepath.Join(super, ".git", "gitpulse", "verify-scratch", "worktree")))
		refusedHard(t, r.main, r.add(checkout))
	}
}

// An organization or a task that forbids a directory forbids a worktree in it,
// however the list spells the directory and whichever checkout asks.
func TestAForbiddenListIsReadTheSameFromEveryCheckout(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	const composed, decomposed = "donn\u00e9es", "donne\u0301es"
	mustMkdir(t, filepath.Join(r.main, "infra", "live"), filepath.Join(r.main, composed), filepath.Join(r.main, ".gitpulse", "worktrees"))
	lane := filepath.Join(r.main, ".gitpulse", "worktrees", "a")
	gitIn(t, r.main, "worktree", "add", "-q", "--detach", lane)
	pool := HostPath{Path: filepath.Join(r.pool, "worktree-2"), Op: dc.OpWrite, Role: HostPathVerifyCheckout}
	infra := HostPath{Path: filepath.Join(r.main, "infra", "live", "wt"), Op: dc.OpWrite, Role: HostPathNewWorktree}
	accented := HostPath{Path: filepath.Join(r.main, decomposed, "wt"), Op: dc.OpWrite, Role: HostPathNewWorktree}
	slash := filepath.ToSlash
	tests := []struct {
		path  HostPath
		lists []string
		only  bool // where the file system reads both spellings as one
	}{
		{pool, []string{"**/.git/**", "**/**/.git/**", ".git/**", ".git/", ".git/gitpulse/verify-scratch/**", "**/verify-scratch/**", "**",
			slash(r.main) + "/.git/**", slash(r.main) + "/.git/", slash(r.main) + "/**", slash(pool.Path), slash(base) + "/**"}, false},
		{infra, []string{"infra/**", "**/infra/**", "infra/", "infra/live/**", "infra/*/wt", slash(r.main) + "/infra/**"}, false},
		{infra, []string{"INFRA/**", "Infra/Live/**", slash(base) + "/REPO/infra/**"}, true},
		{accented, []string{composed + "/**", "**/" + decomposed + "/**", slash(r.main) + "/" + composed + "/**"}, true},
	}
	_, err := os.Stat(filepath.Join(r.main, "INFRA"))
	oneSpelling := err == nil
	for _, tt := range tests {
		if tt.only && !oneSpelling {
			continue
		}
		for _, root := range []string{r.main, r.linked, lane} {
			if d := (FileGate{Root: root, HardRules: true}).EvaluateHostPath(tt.path, hostTask()); d.Blocked() {
				t.Errorf("%s from %s, nothing listed: %+v", tt.path.Path, root, d)
			}
			for _, list := range tt.lists {
				org := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{"unrelated/**", list}}
				if d := org.EvaluateHostPath(tt.path, nil); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard {
					t.Errorf("%s from %s, organization forbids %s: %+v", tt.path.Path, root, list, d)
				}
				task := &dc.Task{ID: "t", ForbiddenChanges: []string{list}}
				if d := (FileGate{Root: root, HardRules: true}).EvaluateHostPath(tt.path, task); d.Rule != RuleForbiddenChange {
					t.Errorf("%s from %s, task forbids %s: %+v", tt.path.Path, root, list, d)
				}
			}
			for _, list := range []string{"src/**", "**/live", "live/**", slash(base) + "/other/**", "*/verify", "../**"} {
				org := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{list}}
				if d := org.EvaluateHostPath(tt.path, hostTask()); d.Blocked() {
					t.Errorf("%s from %s, %s does not name it: %+v", tt.path.Path, root, list, d)
				}
			}
		}
	}
}

// Every path a host command writes is asked about by the same reading of a list.
func TestAForbiddenListIsReadTheSameForEveryWrite(t *testing.T) {
	r := newVerifyRepo(t)
	root, base := r.main, filepath.Dir(r.main)
	const composed, decomposed, umlaut = "donn\u00e9es", "donne\u0301es", "donn\u00f6es"
	mustMkdir(t, filepath.Join(root, "secretdir", "sub"), filepath.Join(root, "src", "deep"), filepath.Join(root, "empty"), filepath.Join(root, "real"),
		filepath.Join(root, "vendor", "lib"))
	for _, name := range []string{"a", "secretdir/k", "secretdir/sub/z", "src/b", "src/deep/key.pem2", "vendor/lib/x", "real/r"} {
		if err := os.WriteFile(filepath.Join(root, filepath.FromSlash(name)), []byte("x"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(root, "vendor", "lib", ".git"), []byte("gitdir: elsewhere\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	mustSymlink(t, filepath.Join(root, "real"), filepath.Join(root, "lnk"))
	mustSymlink(t, filepath.Join(root, "nowhere"), filepath.Join(root, "dangling"))
	lit := func(name string) string { return ":(literal)" + name }
	restore := func(name string) []string { return []string{"git", "restore", "--source", hostOID, "--", lit(name)} }
	rm := func(name string) []string { return []string{"git", "rm", "-r", "-q", "--", lit(name)} }
	clean := func(name string) []string { return []string{"git", "clean", "-f", "-d", "-q", "--", lit(name)} }
	theirs := func(name string) []string { return []string{"git", "checkout", "--theirs", "--", lit(name)} }
	stash := func(name string) []string { return []string{"git", "stash", "push", "--", lit(name)} }
	add := func(name string) []string { return r.add(filepath.Join(root, filepath.FromSlash(name))) }
	remove := func(name string) []string {
		return []string{"git", "worktree", "remove", filepath.Join(root, filepath.FromSlash(name))}
	}
	submodule := func(name string) []string { return []string{"git", "submodule", "update", "--init", "--", name} }
	all := []func(string) []string{restore, rm, clean, theirs, stash}
	abs := filepath.ToSlash(root)
	for _, tt := range []struct {
		list    string
		argvs   []func(string) []string
		path    string
		refused bool
	}{
		// Absolute entries, and `**/` at the top.
		{abs + "/a", all, "a", true}, {abs + "/secretdir/**", all, "secretdir/k", true}, {abs + "/**", all, "a", true},
		{"**/a", all, "a", true}, {"**/a", all, "src/b", false}, {abs + "/b", all, "a", false},
		// What a folder holds.
		{"secretdir/k", all, "secretdir", true}, {"secretdir/**", all, "secretdir", true}, {abs + "/secretdir/k", all, "secretdir", true},
		{"secretdir/sub/z", all, "secretdir", true}, {"**/secretdir/k", all, "secretdir", true}, {"SecretDir/k", all, "secretdir", true},
		{"secretdir/**", []func(string) []string{add, remove}, "secretdir", true}, {"new/**", []func(string) []string{add}, "new", true},
		{"src/deep/k", []func(string) []string{add}, "src", true}, {"secretdir/k", all, "src", false}, {"a/k", all, "a", false},
		// What a pattern names is looked up for a deletion, and refused for a write.
		{"**/*.pem2", []func(string) []string{rm, clean}, "src", true}, {"**/*.pem2", []func(string) []string{rm, clean}, "secretdir", false},
		{"**/*.pem2", []func(string) []string{restore, theirs, stash}, "src", true}, {"**/*.pem2", []func(string) []string{restore, theirs, stash}, "secretdir", true},
		{"**/*.pem2", all, "src/deep/key.pem2", true}, {"**/*.pem2", all, "src/b", false}, {"**/*.pem2", all, "gone.txt", false},
		{"**/*.pem2", all, "empty", false}, {"**/*.pem2", []func(string) []string{submodule}, "vendor/lib", false},
		{"vendor/lib/**", []func(string) []string{submodule}, "vendor/lib", true}, {"docs/*.md", all, "src", false},
		{"**/*.pem2", []func(string) []string{add, remove}, "src", false},
		// Links, in the path and in the entry.
		{"real/**", all, "lnk/r", true}, {"lnk/**", all, "real/r", true}, {abs + "/lnk/new/**", []func(string) []string{add}, "real/new/x", true},
		{"real/**", []func(string) []string{rm}, "dangling", false},
		// Letters that can be written in two ways.
		{composed + "/**", all, decomposed + "/x", true}, {decomposed + "/**", all, composed + "/x", true}, {composed + "/**", all, composed + "/x", true},
		{composed + "/**", []func(string) []string{add}, decomposed + "/wt", true}, {abs + "/" + composed + "/**", []func(string) []string{add}, decomposed + "/wt", true},
		{composed + "/**", []func(string) []string{add}, decomposed, true}, {"\ud55c/**", all, "\u1112\u1161\u11ab/x", true},
		{composed + "/**", all, umlaut + "/x", false}, {decomposed + "/**", all, "a", false}, {decomposed + "/**", all, "src/" + composed, false},
		{decomposed + "/**", all, "donnees/x", false}, {composed + "/**", all, "a", false},
	} {
		for _, argvOf := range tt.argvs {
			argv := argvOf(tt.path)
			for _, by := range []RuleID{RuleOrgForbiddenChange, RuleForbiddenChange} {
				files, task := FileGate{Root: root, HardRules: true}, &dc.Task{ID: "t"}
				if by == RuleOrgForbiddenChange {
					files.OrgForbiddenChanges = []string{"unrelated/**", tt.list}
				} else {
					task.ForbiddenChanges = []string{"unrelated/**", tt.list}
				}
				d, shape := CommandGate{HardRules: true, Root: root}.EvaluateHostCommand(shellLine(argv), argv, task, func(path HostPath) Decision {
					d := files.EvaluateHostPath(path, task)
					if d.Blocked() && d.Severity != Hard && d.Rule != RuleForbiddenChange {
						return allow("no scope declared", path.Path, task.ID)
					}
					return d
				})
				if shape == "" {
					t.Fatalf("%q is not a host shape", argv)
				}
				if tt.path == "dangling" && d.Rule == RuleOutsideRoot {
					continue
				}
				if refused := d.Rule == by; refused != tt.refused || !refused && !reachesAllowlist(d) {
					t.Errorf("%q with %s (%s): %+v", argv, strings.TrimPrefix(tt.list, base), by, d)
				}
			}
		}
	}
}

// Restoring a checkpoint writes files its line does not name. The list is asked
// about each file that would change, and about no other.
func TestARestoredCheckpointChangesNoListedFile(t *testing.T) {
	r := newVerifyRepo(t)
	write := func(name, text string) {
		t.Helper()
		full := filepath.Join(r.main, filepath.FromSlash(name))
		mustMkdir(t, filepath.Dir(full))
		if err := os.WriteFile(full, []byte(text), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	const checkpoint = "refs/gitpulse/turns/claude/s1/1"
	write("infra/changed", "old")
	write("infra/same", "same")
	write("infra/removed", "old")
	gitIn(t, r.main, "add", "-A")
	gitIn(t, r.main, "commit", "-q", "-m", "saved")
	gitIn(t, r.main, "update-ref", checkpoint, "HEAD")
	write("infra/changed", "new")
	write("infra/added", "new")
	if err := os.Remove(filepath.Join(r.main, "infra", "removed")); err != nil {
		t.Fatal(err)
	}
	gitIn(t, r.main, "add", "-A")
	gitIn(t, r.main, "commit", "-q", "-m", "later")
	argv := []string{"git", "read-tree", "--reset", "-u", checkpoint}
	judge := func(root string, list ...string) Decision {
		t.Helper()
		files := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: list}
		d, shape := CommandGate{HardRules: true, Root: root}.EvaluateHostCommand(shellLine(argv), argv, hostTask(), func(path HostPath) Decision {
			return files.EvaluateHostPath(path, hostTask())
		})
		if shape != treeRestoreShape {
			t.Fatalf("%q is no restore: %q", argv, shape)
		}
		return d
	}
	for list, refused := range map[string]bool{
		"infra/changed": true, "infra/added": true, "infra/removed": true, "**/changed": true, filepath.ToSlash(r.main) + "/infra/**": true,
		"infra/same": false, "docs/**": false,
	} {
		if d := judge(r.main, list); (d.Rule == RuleOrgForbiddenChange && d.Severity == Hard) != refused || !refused && !reachesAllowlist(d) {
			t.Errorf("with %s: %+v", list, d)
		}
	}
	// An unsaved change is overwritten too.
	write("infra/same", "unsaved")
	if d := judge(r.main, "infra/same"); d.Rule != RuleOrgForbiddenChange {
		t.Errorf("an unsaved change: %+v", d)
	}
	// What could not be asked is refused, and without a list nothing is asked.
	mustMkdir(t, filepath.Join(r.main, "sub"))
	for _, root := range []string{filepath.Join(r.main, "sub"), t.TempDir()} {
		if d := judge(root, "docs/**"); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard {
			t.Errorf("in %s: %+v", root, d)
		}
		if d := judge(root); !reachesAllowlist(d) {
			t.Errorf("without a list in %s: %+v", root, d)
		}
	}
	gitIn(t, r.main, "update-ref", "-d", checkpoint)
	if d := judge(r.main, "docs/**"); d.Rule != RuleOrgForbiddenChange {
		t.Errorf("a checkpoint that is gone: %+v", d)
	}
}

// Searching a folder is quick enough for the largest ones people have.
func BenchmarkAFolderIsSearchedForListedFiles(b *testing.B) {
	root := b.TempDir()
	for i := range 200 {
		dir := filepath.Join(root, "node_modules", "pkg"+strconv.Itoa(i))
		if err := os.MkdirAll(dir, 0o755); err != nil {
			b.Fatal(err)
		}
		for j := range 500 {
			if err := os.WriteFile(filepath.Join(dir, "f"+strconv.Itoa(j)+".js"), nil, 0o600); err != nil {
				b.Fatal(err)
			}
		}
	}
	files := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{"**/*.pem2", "**/secret/**", "infra/**"}}
	path := HostPath{Path: "node_modules", Op: dc.OpDelete, Role: HostPathWrite}
	for b.Loop() {
		if d := files.EvaluateHostPath(path, nil); d.Rule == RuleOrgForbiddenChange {
			b.Fatalf("%+v", d)
		}
	}
}

// A folder that was not searched to its end is not one that holds nothing.
func TestAFolderTooLargeToSearchIsRefused(t *testing.T) {
	r := newVerifyRepo(t)
	mustMkdir(t, filepath.Join(r.main, "many"), filepath.Join(filepath.Dir(r.main), "outside"))
	for i := range 4 {
		if err := os.WriteFile(filepath.Join(r.main, "many", string(rune('a'+i))), nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.WriteFile(filepath.Join(filepath.Dir(r.main), "outside", "x.key2"), nil, 0o600); err != nil {
		t.Fatal(err)
	}
	mustSymlink(t, filepath.Join(filepath.Dir(r.main), "outside"), filepath.Join(r.main, "many", "zz"))
	files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{"**/*.key2"}}
	path := HostPath{Path: "many", Op: dc.OpDelete, Role: HostPathWrite}
	if d := files.EvaluateHostPath(path, nil); d.Rule == RuleOrgForbiddenChange {
		t.Errorf("a link in the folder was followed: %+v", d)
	}
	old := hostFolderCap
	t.Cleanup(func() { hostFolderCap = old })
	hostFolderCap = 3
	if d := files.EvaluateHostPath(path, nil); d.Rule != RuleOrgForbiddenChange || d.Severity != Hard || !strings.Contains(d.Reason, "too many files") {
		t.Errorf("%+v", d)
	}
}

func FuzzAHostPathNeverLeadsIntoAGitDirectory(f *testing.F) {
	base := f.TempDir()
	repo, bare := filepath.Join(base, "repo"), filepath.Join(base, "bare")
	for _, dir := range []string{filepath.Join(repo, ".git"), bare} {
		for _, sub := range []string{"objects", "refs"} {
			if err := os.MkdirAll(filepath.Join(dir, sub), 0o755); err != nil {
				f.Fatal(err)
			}
		}
		if err := os.WriteFile(filepath.Join(dir, "HEAD"), []byte("ref: refs/heads/main\n"), 0o600); err != nil {
			f.Fatal(err)
		}
	}
	f.Add("bare/hooks")
	f.Add("repo/.git/hooks")
	f.Add("x/../bare//hooks")
	f.Add("REPO/.GIT/x")
	f.Fuzz(func(t *testing.T, rel string) {
		if strings.ContainsRune(rel, 0) || !filepath.IsLocal(rel) {
			t.Skip()
		}
		path := base + "/" + rel
		d := FileGate{Root: repo, HardRules: true}.EvaluateHostPath(HostPath{Path: path, Op: dc.OpWrite, Role: HostPathNewWorktree}, nil)
		if d.Blocked() {
			return
		}
		for dir := filepath.Clean(path); len(dir) > len(base); dir = filepath.Dir(dir) {
			if info, err := os.Stat(dir); err == nil && (sameAs(info, bare) || sameAs(info, filepath.Join(repo, ".git"))) {
				t.Fatalf("%q leads into %s", path, dir)
			}
		}
		if slices.ContainsFunc(strings.Split(rel, "/"), func(part string) bool { return strings.EqualFold(part, ".git") }) {
			t.Fatalf("%q names a git directory", path)
		}
	})
}

func sameAs(info os.FileInfo, path string) bool {
	other, err := os.Stat(path)
	return err == nil && os.SameFile(info, other)
}

// A link leads where the system takes it, wherever its text has a `..`.
func TestALinkIsFollowedAsTheSystemFollowsIt(t *testing.T) {
	r := newVerifyRepo(t)
	base := filepath.Dir(r.main)
	side := filepath.Join(base, "side")
	skill := filepath.Join(r.main, ".claude", "skills", "s1")
	mustMkdir(t, skill, side, filepath.Join(base, "open", "deep", "er"), filepath.Join(r.main, ".git", "refs", "heads"))
	link := func(name, target string) string {
		t.Helper()
		mustSymlink(t, target, filepath.Join(side, name))
		return filepath.Join(side, name)
	}
	link("skill", skill)
	link("heads", filepath.Join(r.main, ".git", "refs", "heads"))
	link("open", filepath.Join(base, "open", "deep", "er"))
	link("same", "skill")
	protected := []string{
		link("end", "skill/.."),
		link("slash", "skill/../"),
		link("dot", "skill/../."),
		link("twice", "skill/../.."),
		link("middle", "skill/../s1"),
		link("start", "../side/skill/.."),
		link("absolute", filepath.Join(side, "skill")+"/.."),
		link("git", "heads/.."),
		link("chain", "end/.."),
		link("longer", "chain/skills"),
		link("again", "same/.."),
		filepath.Join(link("up", ".."), "side", "end"),
	}
	mustSymlink(t, "..", filepath.Join(skill, "parent"))
	protected = append(protected, link("alone", "skill/parent"))
	for _, in := range protected {
		path := filepath.Join(in, "wt")
		refusedHard(t, r.main, r.add(path))
		refusedHard(t, r.linked, r.add(path))
		for _, verb := range []string{"remove --force", "lock", "unlock"} {
			refusedHard(t, r.main, append(append([]string{"git", "worktree"}, strings.Fields(verb)...), path))
		}
	}
	for _, in := range []string{
		link("free", "open/.."), link("free-slash", "open/../"), link("free-middle", "open/../er"), link("free-chain", "free/.."),
	} {
		allowedHost(t, r.main, r.add(filepath.Join(in, "wt")))
	}
	// A list is read at the same place.
	files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{filepath.Join(base, "open", "deep") + "/**"}}
	for _, name := range []string{"free", "free-slash", "free-middle"} {
		path := HostPath{Path: filepath.Join(side, name, "wt"), Op: dc.OpWrite, Role: HostPathNewWorktree}
		if d := files.EvaluateHostPath(path, nil); d.Rule != RuleOrgForbiddenChange {
			t.Errorf("%s: %+v", name, d)
		}
	}
	files.OrgForbiddenChanges = []string{filepath.Join(side, "open") + "/../wt"}
	if d := files.EvaluateHostPath(HostPath{Path: filepath.Join(base, "open", "deep", "wt"), Op: dc.OpWrite, Role: HostPathNewWorktree}, nil); d.Rule != RuleOrgForbiddenChange {
		t.Errorf("an entry with a `..` after a link: %+v", d)
	}
	// So is the checkout a command runs in.
	files = FileGate{Root: filepath.Join(side, "open") + "/..", HardRules: true}
	if d := files.EvaluateHostPath(HostPath{Path: "src/a.go", Op: dc.OpWrite, Role: HostPathWrite}, hostTask()); d.Rule != RuleOutsideRoot {
		t.Errorf("a checkout with a `..` after a link: %+v", d)
	}
}

// A link that leads to a file not there yet, by a `..` that its text places
// elsewhere, is refused: writing through it would make the file there.
func TestADanglingLinkIsNotReadByItsText(t *testing.T) {
	root, outside := t.TempDir(), t.TempDir()
	mustMkdir(t, filepath.Join(outside, "deep"), filepath.Join(root, "dir"))
	mustSymlink(t, filepath.Join(outside, "deep"), filepath.Join(root, "away"))
	mustSymlink(t, "away/../new.txt", filepath.Join(root, "a.txt"))
	mustSymlink(t, "dir/../new.txt", filepath.Join(root, "b.txt"))
	if name, out := NormalizeRepoPath(root, "a.txt"); !out {
		t.Errorf("a.txt is read as %q in the repository", name)
	}
	if name, out := NormalizeRepoPath(root, "b.txt"); out || name != "new.txt" {
		t.Errorf("b.txt: %q outside=%v", name, out)
	}
}

// What rules a name out before the matcher is asked never rules out a match.
func FuzzAHostPatternMatchesAsTheMatcherDoes(f *testing.F) {
	for _, seed := range [][2]string{
		{"**/*.pem", "a/b.PEM"}, {"infra/**", "infra/x"}, {"a*a", "a"}, {"[ab]c*d", "bcxd"}, {"x[", "x["}, {"x[]]y", "x]y"},
		{"\u017fecrets/**", "secrets/x"}, {"\u212aeys", "KEYS"}, {"a\xff*", "A\xfe1"}, {"", ""}, {"*", ""}, {"?", "é"}, {"a/*/b/?c", "A/x/B/dC"},
	} {
		f.Add(seed[0], seed[1])
	}
	f.Fuzz(func(t *testing.T, pattern, name string) {
		mt := matcherOf(nil)
		if got, want := newHostPattern(pattern).matches(mt, newHostName(name)), mt.anyFold([]string{pattern}, name); got != want {
			t.Errorf("%q for %q: %v, the matcher says %v", pattern, name, got, want)
		}
	})
}

// One host command has one time limit, whatever part of it is slow.
func TestAHostCommandThatTakesTooLongIsRefused(t *testing.T) {
	r := newVerifyRepo(t)
	mustMkdir(t, filepath.Join(r.main, "many"))
	for i := range 300 {
		if err := os.WriteFile(filepath.Join(r.main, "many", "f"+strconv.Itoa(i)), nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	old := hostRequestTimeout
	t.Cleanup(func() { hostRequestTimeout = old })
	hostRequestTimeout = 0
	argv := []string{"git", "rm", "-f", "--", ":(literal)a.go", ":(literal)b.go"}
	if d, matched := judgeHost(r.main, argv, hostTask()); !matched || !d.Blocked() || d.Severity != Hard || !strings.Contains(d.Reason, "longer than allowed") {
		t.Errorf("matched=%v %+v", matched, d)
	}
	files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{"**/*.pem"}}
	d := files.EvaluateHostPath(HostPath{Path: "many", Op: dc.OpDelete, Role: HostPathWrite}, nil)
	if d.Rule != RuleOrgForbiddenChange || !strings.Contains(d.Reason, "took too long") {
		t.Errorf("a folder: %+v", d)
	}
	d = files.EvaluateHostPath(HostPath{Path: "HEAD", Op: dc.OpWrite, Role: HostPathTree}, nil)
	if d.Rule != RuleOrgForbiddenChange || !strings.Contains(d.Reason, "took longer than") {
		t.Errorf("a tree: %+v", d)
	}
}

// A list of changed files that was cut short is not judged: what was cut may be
// what the list forbids.
func TestATreeThatChangesTooMuchToListIsRefused(t *testing.T) {
	r := newVerifyRepo(t)
	if err := os.WriteFile(filepath.Join(r.main, "added.txt"), nil, 0o600); err != nil {
		t.Fatal(err)
	}
	gitIn(t, r.main, "add", "added.txt")
	files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{"**/*.pem"}}
	tree := HostPath{Path: "HEAD", Op: dc.OpWrite, Role: HostPathTree}
	if d := files.EvaluateHostPath(tree, nil); d.Rule == RuleOrgForbiddenChange {
		t.Fatalf("a whole list: %+v", d)
	}
	old := hostTreeOutputCap
	t.Cleanup(func() { hostTreeOutputCap = old })
	hostTreeOutputCap = 1
	if d := files.EvaluateHostPath(tree, nil); d.Rule != RuleOrgForbiddenChange || !strings.Contains(d.Reason, "too many of them") {
		t.Errorf("a list cut short: %+v", d)
	}
}

// What many paths have in common is read once for all of them: the folders they
// are in, and the list.
func TestAHostCommandReadsWhatItsPathsShareOnce(t *testing.T) {
	r := newVerifyRepo(t)
	request := newHostRequest(r.main)
	files := FileGate{Root: r.main, HardRules: true, OrgForbiddenChanges: []string{"infra/**", "**/*.pem"}}
	mustMkdir(t, filepath.Join(r.main, "src", "deep"))
	ask := func(n int) {
		for i := range n {
			path := HostPath{Path: "src/deep/f" + strconv.Itoa(i), Op: dc.OpDelete, Role: HostPathWrite, request: request}
			if d := files.EvaluateHostPath(path, hostTask()); d.Rule == RuleOrgForbiddenChange {
				t.Fatalf("%+v", d)
			}
		}
	}
	ask(1)
	lists, reads := len(request.lists), len(request.links)+len(request.followed)
	ask(101)
	if len(request.lists) != lists {
		t.Errorf("the list was read %d times, not %d", len(request.lists), lists)
	}
	// A path itself is looked at under each name of the root, as a link and followed.
	if more := len(request.links) + len(request.followed) - reads; more > 4*100 {
		t.Errorf("100 more paths in the same folder took %d more reads", more)
	}
}

// patternCounter is GoMatcher, and counts the patterns it is asked about.
type patternCounter struct{ asked int }

func (m *patternCounter) MatchAny(patterns []string, name string) (bool, error) {
	m.asked += len(patterns)
	return GoMatcher.MatchAny(patterns, name)
}

func (m *patternCounter) MatchAnyFold(patterns []string, name string) (bool, error) {
	m.asked += len(patterns)
	return GoMatcher.MatchAnyFold(patterns, name)
}

// A long list costs the matcher nothing for the names it cannot match, so a
// large folder is searched in time.
func TestALongListIsAskedOnlyWhereItCanMatch(t *testing.T) {
	r := newVerifyRepo(t)
	mustMkdir(t, filepath.Join(r.main, "many"))
	for i := range 100 {
		if err := os.WriteFile(filepath.Join(r.main, "many", "f"+strconv.Itoa(i)+".js"), nil, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	var list []string
	for i := range 32 {
		n := strconv.Itoa(i)
		list = append(list, "infra"+n+"/**", "**/*.pem"+n, "deploy/env"+n+"/secrets.yaml", "**/private"+n+"/**")
	}
	counted := &patternCounter{}
	files := FileGate{Root: r.main, HardRules: true, Matcher: counted, OrgForbiddenChanges: list}
	if d := files.EvaluateHostPath(HostPath{Path: "many", Op: dc.OpDelete, Role: HostPathWrite}, hostTask()); d.Rule == RuleOrgForbiddenChange {
		t.Fatalf("%+v", d)
	}
	if counted.asked > 1000 {
		t.Errorf("the matcher was asked about %d patterns for 100 files and %d entries", counted.asked, len(list))
	}
}
