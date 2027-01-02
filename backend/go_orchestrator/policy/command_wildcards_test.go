package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"
)

// patternRepo is a repository that tracks src/main.go, docs/a.md and the given
// extra files.
func patternRepo(t *testing.T, tracked ...string) string {
	t.Helper()
	root := hostRepo(t)
	patternGit(t, root, "init", "-q", "-b", "main")
	writeFiles(t, root, append([]string{"src/main.go", "docs/a.md"}, tracked...)...)
	patternGit(t, root, "add", "-A", "-f")
	patternGit(t, root, "commit", "-q", "-m", "start")
	return root
}

func patternGit(t *testing.T, root string, args ...string) {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", root, "-c", "user.name=T", "-c", "user.email=t@example.com",
		"-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"}, args...)...)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL="+os.DevNull, "GIT_CONFIG_NOSYSTEM=1")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
}

func writeFiles(t *testing.T, root string, names ...string) {
	t.Helper()
	for _, name := range names {
		path := filepath.Join(root, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(name), 0o644); err != nil {
			t.Fatal(err)
		}
	}
}

// judgeLine is the verdict of the hard rules on line, with nothing allowlisted.
func judgeLine(root, line string) Decision {
	return CommandGate{HardRules: true, Root: root}.EvaluateCommand(line, nil)
}

func judgeInTime(root, line string, allowance time.Duration) Decision {
	return CommandGate{HardRules: true, Root: root, Time: NewLineTime(nil, allowance)}.EvaluateCommand(line, nil)
}

func TestAPatternAimedAtAProtectedNameIsRefused(t *testing.T) {
	t.Parallel()
	root := patternRepo(t) // holds nothing protected: the pattern is enough
	refused := map[RuleID][]string{
		RuleSecretPath: {
			".e*", ".E*", ".en?", "[.]env", ".*", "*env", "?env", "*.env", "config/.e*", "id_*", "*.pe?", "*.key*",
			"secre*", "[!a]env", "[a-z.]env", ".n*rc", "config*env", "src*.env", ".a*/credentials",
		},
		RuleRestrictedPath: {".gi?", ".gi*", ".cla*", ".devco*", "CLAUDE*", "AGENT?.md", ".mcp.*"},
	}
	commands := []string{
		"git rm -f -- %", "git checkout -- %", "git checkout --ours -- %", "git checkout %", "git checkout % src/main.go",
		"git --glob-pathspecs rm -f -- %", "git --noglob-pathspecs rm -f -- %", "git --icase-pathspecs rm -f -- %",
		"GIT_LITERAL_PATHSPECS=1 git rm -f -- %", "GIT_GLOB_PATHSPECS=1 git rm -f -- %", "GIT_NOGLOB_PATHSPECS=1 git rm -f -- %",
		"GIT_ICASE_PATHSPECS=1 git rm -f -- %", "env GIT_LITERAL_PATHSPECS=1 git rm -f -- %", "env GIT_GLOB_PATHSPECS=1 git rm -f -- %",
		"env GIT_NOGLOB_PATHSPECS=1 git rm -f -- %", "env GIT_ICASE_PATHSPECS=1 git rm -f -- %",
		"git checkout HEAD %", "git restore %", "git clean -fdx -- %", "git mv % old", "git --literal-pathspecs rm -f -- %",
		"echo ok && git rm -f -- %",
	}
	for rule, patterns := range refused {
		for _, pattern := range patterns {
			for _, command := range commands {
				line := strings.Replace(command, "%", "'"+pattern+"'", 1)
				d := judgeLine(root, line)
				if d.Action != Deny || d.Severity != Hard || d.Rule != rule {
					t.Errorf("%s: got %s %s, want a hard %s", line, d.Action, d.Rule, rule)
				} else if !strings.Contains(d.Reason, "Name the files") {
					t.Errorf("%s: the refusal does not say what to do: %s", line, d.Reason)
				}
			}
		}
	}
	for _, line := range []string{"rm -f .e*", "rm -f .en?", "mv .e* old", "cp x .e*"} {
		if d := judgeLine(root, line); d.Action != Deny || d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s", line, d.Action, d.Rule)
		}
	}
}

func TestBroadPatternsPassWhereNothingIsProtected(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "package.json", "a.yaml", "a.toml", "a.txt")
	writeFiles(t, root, ".gitignore", ".env")
	if err := os.WriteFile(filepath.Join(root, ".gitignore"), []byte(".env\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, line := range []string{
		"git rm -f -- '*'", "git rm -f -- 'src/*'", "git rm -f -- 'src/**'", "git rm -r -- src", "git rm -f -- '*.*'",
		"git checkout .", "git checkout -- '*'", "git checkout -- src", "git checkout -- '*.json'", "git checkout -- '*.yaml'",
		"git checkout -- '*.toml'", "git checkout -- '*.txt'", "git checkout -- '*.md'", "git checkout HEAD -- 'docs/*'",
		"git checkout main", "git checkout -b '.e'", "git checkout src/", "git checkout ':/'", "git checkout ':(literal)src'", "git restore '*'",
		"git restore src", "git restore -s HEAD src", "git mv 'src/*' lib", "git clean -fd src", "git clean -fd -- '*'",
		"git rm -f -- '.{env,x}'", "rm -f '.e*'", "git add -- '.e*'", "git reset -- '.e*'",
		"git restore --staged '.e*'",
	} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
}

// Ordinary work, in a repository that tracks prompt files and agent settings:
// none of it is aimed at a protected name, and none of it reaches a credential.
func TestEverydayPatternsAreNotAimed(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "CLAUDE.md", "src/AGENTS.md", ".claude/settings.json", ".agents/skills/a/SKILL.md", "opencode.json",
		".env.example", "test_a.py", "config.json", "src/secrets/mod.rs", "credentials/broker.go")
	for _, pattern := range []string{
		"test_*", "src/foo*", "config*", "s*", "se*", "c*", "i*", "id*", "e*", "*e", "*s", "a*", "agent*", "*agent*", "*claude*",
		"*.test.ts", "*test*", "*local*", "*dev*", "*git*", "*key*", "*_key.rs", "*.k*", "*.p*", "*.py", "*.json", "*.yaml", "*.toml",
		"*.txt", "*.md", "*.*", "*", "**", "src/**", "**/*.go", "src/*_test.go", "docs/*", ".v*", ".c*", ".g*", "*.d.ts", "*env.rs",
		"src/env*", "[a-c]*", "package*.json",
	} {
		for _, command := range []string{"git rm -f -- %", "git checkout -- %", "git checkout HEAD -- %", "git restore %", "git clean -fd -- %"} {
			line := strings.Replace(command, "%", "'"+pattern+"'", 1)
			if d := judgeLine(root, line); d.Severity == Hard {
				t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
			}
		}
	}
	for _, line := range []string{"git checkout .", "git checkout src", "git restore src"} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
}

func TestAShellWildcardThatNamesNothingIsLeftAlone(t *testing.T) {
	t.Parallel()
	root := patternRepo(t)
	for _, line := range []string{"rm -f *", "rm -f *.o", "cp src/*.go docs", "mv docs/*.md src"} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
}

func TestBroadPatternsAreRefusedWhereTheyReachAProtectedFile(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "src/.env", "secrets/token", "config/credentials/a.json", "conf/server.key")
	for _, line := range []string{
		"git rm -f -- '*'", "git rm -f -- 'src/*'", "git rm -r -- src", "git rm -r -f -- secrets", "git checkout .",
		"git checkout src", "git checkout src docs", "git checkout -- 'conf/*'", "git rm -r config/credentials", "git checkout ':(top)secrets'", "git checkout HEAD -- src", "git restore src",
		"git restore '*'", "git mv src lib", "git checkout ':/'", "git checkout ':(glob)src/*'", "git --icase-pathspecs rm -r SECRETS",
		"git -C . rm -r src", "GIT_ICASE_PATHSPECS=1 git rm -r -f -- SECRETS", "env GIT_ICASE_PATHSPECS=1 git rm -r -f -- SECRETS",
		"export GIT_ICASE_PATHSPECS=1; git rm -r -f -- SECRETS", "git rm -f -- '**/s*'",
		"GIT_LITERAL_PATHSPECS=1 git rm -f -- '*'",
	} {
		if d := judgeLine(root, line); d.Action != Deny || d.Severity != Hard || d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s, want a hard path.secret", line, d.Action, d.Rule)
		}
	}
	for _, line := range []string{"git checkout ':(literal).env'", "git checkout ':(icase).ENV'", "git checkout ':(top).e*'"} {
		if d := judgeLine(root, line); d.Action != Deny || d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s", line, d.Action, d.Rule)
		}
	}
}

// The refusal names the one file in the way, so the work can go on around it.
func TestABroadRefusalNamesTheFileInTheWay(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, ".npmrc", "nested/config/credentials/key.pem", "nested/config/credentials/load.go", "lib/a.go")
	for line, file := range map[string]string{
		"git checkout .":            "`.npmrc`",
		"git checkout -- '*'":       "`.npmrc`",
		"git rm -r nested":          "`nested/config/credentials/key.pem`",
		"git restore nested/config": "`nested/config/credentials/key.pem`",
		"git clean -fdx -- '*'":     "",
		"git checkout -- src lib":   "",
		"git checkout -- 'src/*'":   "",
		"git restore lib docs/a.md": "",
	} {
		d := judgeLine(root, line)
		if file == "" {
			if d.Severity == Hard {
				t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
			}
			continue
		}
		if d.Rule != RuleSecretPath || !strings.Contains(d.Reason, file) || !strings.Contains(d.Reason, "List the paths") {
			t.Errorf("%s: got %s: %s", line, d.Rule, d.Reason)
		}
	}
}

// `**/` reads as "in any folder, or none" to a glob, so a root file counts.
func TestAGlobReachesTheRootToo(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "server.key")
	for _, line := range []string{"git --glob-pathspecs rm -f -- '**/s*'", "GIT_GLOB_PATHSPECS=1 git rm -f -- '**/s*'"} {
		if d := judgeLine(root, line); d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s", line, d.Action, d.Rule)
		}
	}
}

func TestCleanIsRefusedOnlyForWhatItWouldDelete(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "src/.env")
	writeFiles(t, root, "build/.env.local")
	if d := judgeLine(root, "git clean -fd src"); d.Severity == Hard {
		t.Errorf("a tracked file is not cleaned: %s", d.Reason)
	}
	if d := judgeLine(root, "git clean -fd build"); d.Rule != RuleSecretPath {
		t.Errorf("an untracked credential file: got %s", d.Rule)
	}
	if err := os.WriteFile(filepath.Join(root, ".gitignore"), []byte(".env.local\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for line, refused := range map[string]bool{
		"git clean -fd build": false, "git clean -fdx build": true, "git clean -fdX build": true,
	} {
		if d := judgeLine(root, line); (d.Rule == RuleSecretPath) != refused {
			t.Errorf("%s with an ignored credential file: got %s, want refused=%v", line, d.Rule, refused)
		}
	}
}

func TestAFileOfTheRevisionRestoredFromCounts(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "src/.env")
	patternGit(t, root, "rm", "-q", "src/.env")
	patternGit(t, root, "commit", "-q", "-m", "drop it")
	for line, refused := range map[string]bool{
		"git checkout -- src": false, "git checkout HEAD~1 -- src": true, "git checkout HEAD~1 src": true,
		"git restore --source=HEAD~1 src": true, "git restore -s HEAD~1 src": true, "git restore src": false,
	} {
		if d := judgeLine(root, line); (d.Rule == RuleSecretPath) != refused {
			t.Errorf("%s: got %s %s, want refused=%v", line, d.Action, d.Rule, refused)
		}
	}
}

// Git takes the files from the revision it reads in the line, however that is
// spelled (#1063).
func TestTheRevisionGitReadsIsTheOneAskedAbout(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "src/.env")
	patternGit(t, root, "branch", "secret")
	patternGit(t, root, "branch", "src") // the name of a folder too
	patternGit(t, root, "checkout", "-q", "-b", "side")
	writeFiles(t, root, "docs/side.md")
	patternGit(t, root, "add", "-A")
	patternGit(t, root, "commit", "-q", "-m", "side")
	patternGit(t, root, "checkout", "-q", "main")
	patternGit(t, root, "rm", "-q", "src/.env")
	patternGit(t, root, "commit", "-q", "-m", "drop it")
	patternGit(t, root, "branch", "clean")

	for _, line := range []string{
		"git restore --staged --workt -- '.e*'", "git restore --staged --workt --source=HEAD~1 -- '*'",
		"git restore --sou=HEAD~1 -- '*'", "git restore --sou HEAD~1 -- src", "git restore -s HEAD --source=HEAD~1 -- '*'",
		"git restore --source=HEAD -s HEAD~1 -- '*'", "git checkout --conflict merge HEAD~1 -- '*'", "git checkout -p -U 3 HEAD~1 -- src",
		"git checkout --conf merge HEAD~1 src", "git checkout src -- src", "git restore --source=src src",
		"git checkout - -- src", "git checkout - src", "git checkout HEAD...secret -- src", "git checkout secret... src",
		"git restore --source=...side -- src", "git restore -s main...side src",
		"git clean -f --excl -n src; git checkout secret -- src",
	} {
		if d := judgeLine(root, line); d.Action != Deny || d.Severity != Hard || d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s: %s", line, d.Action, d.Rule, d.Reason)
		}
	}
	// A revision that is not there yet: what it will hold is not known.
	for _, line := range []string{
		"git restore --source=nosuch -- '*'", "git restore -s nosuch src", "git checkout nosuch -- src", "git checkout nosuch...HEAD -- src", "git restore --source=- src",
		"git tag t HEAD~1 && git checkout t -- src",
	} {
		if d := judgeLine(root, line); d.Rule != RuleSecretPath || !strings.Contains(d.Reason, "git knows no revision") {
			t.Errorf("%s: got %s %s: %s", line, d.Action, d.Rule, d.Reason)
		}
	}
	// What these reach holds nothing protected, or the gate cannot tell which
	// revision they mean and asks about the index, as it always has.
	for _, line := range []string{
		"git restore --source=HEAD src", "git restore --sou=clean -- src", "git restore -s HEAD~1 -s HEAD src", "git checkout HEAD -- src", "git checkout clean src",
		"git checkout HEAD...clean -- src", "git checkout ...clean src", "git restore --source=main... src",
		"git restore --source=$BASE -- src/", "git checkout $BASE -- src/", "git checkout $BASE...HEAD -- src", `git checkout "$BASE" src`,
		"git checkout src docs", "git checkout 'app/[...slug]' src", "git checkout docs/gone.md src", "git checkout docs src", "git checkout --detach", "git checkout -b new HEAD",
		"git restore --staged --workt -- src/main.go", "git restore --staged --source=nosuch src",
	} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
	patternGit(t, root, "checkout", "-q", "clean")
	patternGit(t, root, "checkout", "-q", "main")
	for _, line := range []string{"git checkout - -- src", "git checkout - src"} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s, from a branch without a secret: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
}

// A word that is a folder now is a revision once an earlier command of the line
// has moved the folder away.
func TestAWordThatMayBeARevisionIsAskedAboutAsOne(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "docs/.env")
	patternGit(t, root, "branch", "src")
	patternGit(t, root, "rm", "-q", "docs/.env")
	patternGit(t, root, "commit", "-q", "-m", "drop it")
	for _, line := range []string{
		"mv src old; git checkout --detach --no-detach src docs", "mv src old; git checkout src docs", "mv src old && git checkout --no-orphan src docs",
		"git checkout src -- docs", "rm -r src; git checkout -q src docs/", "git checkout --detach --no-detach src docs src",
	} {
		if d := judgeLine(root, line); d.Action != Deny || d.Severity != Hard || d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s: %s", line, d.Action, d.Rule, d.Reason)
		}
	}
	for _, line := range []string{"git checkout src", "git checkout src/", "git checkout docs src", "git checkout src/ docs/a.md"} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
}

// A folder is the same one in each spelling, and the path rules refuse only the
// spellings that lead somewhere they protect.
func TestAFolderIsAskedAboutInAnySpelling(t *testing.T) {
	t.Parallel()
	root := filepath.ToSlash(patternRepo(t, "docs/.env"))
	patternGit(t, root, "branch", "secret")
	for _, there := range []bool{true, false} {
		lines := []string{"git checkout secret -- %", "git checkout secret %", "git restore -s secret %", "git restore --source=secret -- %"}
		if there {
			lines = append(lines, "git checkout %", "git checkout -- %", "git restore %", "git rm -r %", "git mv % old")
		} else {
			patternGit(t, root, "rm", "-q", "docs/.env")
			patternGit(t, root, "commit", "-q", "-m", "drop it")
		}
		for _, line := range lines {
			for _, folder := range []string{
				"docs", "./docs", "docs/.", "docs/", "docs//", ".//docs", "docs/../docs", "a/../docs", "./a/../docs/", "a/b/../../docs", "docs/x/..", "'a/../docs/*'", "'src/../*'",
				root + "/docs", root + "/a/../docs/", "'" + root + "/docs/*'", "'" + root + "/*'",
			} {
				line := strings.ReplaceAll(line, "%", folder)
				if d := judgeLine(root, line); d.Action != Deny || d.Severity != Hard || d.Rule != RuleSecretPath {
					t.Errorf("%s: got %s %s: %s", line, d.Action, d.Rule, d.Reason)
				}
			}
			for _, folder := range []string{"src", "./src", "a/../src", "docs/../src/", "'a/../src/*'", root + "/src", root + "/src/main.go", "docs/../docs/a.md", "a/../src/new.go"} {
				line := strings.ReplaceAll(line, "%", folder)
				if d := judgeLine(root, line); d.Severity == Hard {
					t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
				}
			}
		}
	}
	for _, line := range []string{"rm docs/../.e*", "rm " + root + "/.e*", "rm a/../config/id_*"} {
		if d := judgeLine(root, line); d.Severity != Hard || d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s: %s", line, d.Action, d.Rule, d.Reason)
		}
	}
}

// A lone word of checkout is looked for where git looks for it. On Windows an
// absolute one begins with a drive, and nothing else says that it is a path.
func TestALoneWordOfCheckoutIsFoundInAnySpelling(t *testing.T) {
	t.Parallel()
	root := filepath.ToSlash(patternRepo(t))
	for word, want := range map[string]bool{
		"docs": true, "docs/": true, root + "/docs": true, root + "/a/../docs/": true, "a/../docs": true,
		root + "/nosuch": false, "main": false, root + "/docs/a.md": false,
	} {
		q := gitQuestion{root: root, dir: root, sub: "checkout", args: []shellWord{{text: word}}}
		if got := q.firstCheckoutWord() != ""; got != want {
			t.Errorf("%s: taken for a folder = %v, want %v", word, got, want)
		}
	}
}

// Without a branch to go back to, `-` names nothing, and git says so itself.
func TestNoEarlierBranchIsNoRefusal(t *testing.T) {
	t.Parallel()
	root := patternRepo(t)
	if d := judgeLine(root, "git checkout - -- src"); d.Severity == Hard {
		t.Errorf("refused by %s: %s", d.Rule, d.Reason)
	}
}

// A merge in progress has several versions of a file in the index.
func TestAConflictedIndexAnswersForARevision(t *testing.T) {
	t.Parallel()
	root := patternRepo(t)
	for branch, text := range map[string]string{"a": "one\n", "b": "two\n"} {
		patternGit(t, root, "checkout", "-q", "-b", branch, "main")
		if err := os.WriteFile(filepath.Join(root, "src", "main.go"), []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
		patternGit(t, root, "commit", "-q", "-am", branch)
	}
	merge := exec.Command("git", "-C", root, "-c", "user.name=T", "-c", "user.email=t@example.com", "merge", "a", "b")
	if out, err := merge.CombinedOutput(); err == nil {
		t.Fatalf("the merge has no conflict: %s", out)
	}
	for _, line := range []string{"git checkout HEAD -- src", "git restore --source=a src", "git checkout a...b -- src"} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: refused by %s: %s", line, d.Rule, d.Reason)
		}
	}
}

// `git clean` with a shortened --exclude, whose value looks like an option.
func TestTheValueOfAShortenedExcludeSelectsNothing(t *testing.T) {
	t.Parallel()
	root := patternRepo(t)
	writeFiles(t, root, "build/.env.local")
	for _, line := range []string{"git clean -fd --excl -X -- build", "git clean -fd --excl -n -- build"} {
		if d := judgeLine(root, line); d.Rule != RuleSecretPath {
			t.Errorf("%s: got %s %s", line, d.Action, d.Rule)
		}
	}
}

func TestAskingGitRunsNoProgramOfTheRepositorys(t *testing.T) {
	t.Parallel()
	root := patternRepo(t)
	ran := filepath.Join(t.TempDir(), "ran")
	script := filepath.Join(t.TempDir(), "program.sh")
	if err := os.WriteFile(script, []byte("#!/bin/sh\necho ran >> '"+ran+"'\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	patternGit(t, root, "config", "core.fsmonitor", script)
	patternGit(t, root, "config", "core.pager", script)
	patternGit(t, root, "config", "core.hooksPath", filepath.Dir(script))
	patternGit(t, root, "config", "alias.ls-files", "!"+script)
	_ = os.Remove(ran) // git config itself asks nothing of the monitor
	for _, line := range []string{"git checkout .", "git clean -fdx -- '*'", "git checkout HEAD -- src"} {
		if d := judgeLine(root, line); d.Severity == Hard {
			t.Errorf("%s: %s", line, d.Reason)
		}
	}
	if _, err := os.Stat(ran); err == nil {
		t.Fatal("asking git which files a pattern reaches ran the repository's own program")
	}
}

// A partial clone fetches what it lacks from where its configuration says, by the
// program its configuration names. The gate asks without that, and what git then
// cannot read is refused: the command itself would fetch it.
func TestAskingGitFetchesNothing(t *testing.T) {
	t.Parallel()
	origin := patternRepo(t, "src/.env")
	patternGit(t, origin, "rm", "-q", "src/.env")
	patternGit(t, origin, "commit", "-q", "-m", "drop it")
	patternGit(t, origin, "config", "uploadpack.allowFilter", "true")
	root := filepath.Join(t.TempDir(), "clone")
	patternGit(t, origin, "clone", "-q", "--filter=tree:0", "file://"+filepath.ToSlash(origin), root)

	ran := filepath.Join(t.TempDir(), "ran")
	script := filepath.Join(t.TempDir(), "program.sh")
	if err := os.WriteFile(script, []byte("#!/bin/sh\necho ran >> '"+ran+"'\nexit 1\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for key, value := range map[string]string{
		"remote.origin.url": "ssh://nowhere.invalid/x", "core.sshCommand": script, "core.gitProxy": script, "core.askPass": script,
		"credential.helper": "!" + script, "core.alternateRefsCommand": script, "remote.origin.uploadpack": script,
		"core.pager": script, "pager.ls-files": script, "pager.merge-base": script, "core.fsmonitor": script, "core.editor": script,
		"diff.external": script, "diff.x.textconv": script, "diff.x.command": script, "filter.x.clean": script, "filter.x.smudge": script,
		"filter.x.process": script, "gpg.program": script, "gc.auto": "1", "alias.merge-base": "!" + script, "core.hooksPath": filepath.Dir(script),
	} {
		patternGit(t, root, "config", key, value)
	}
	writeFiles(t, root, ".git/info/attributes")
	if err := os.WriteFile(filepath.Join(root, ".git", "info", "attributes"), []byte("* filter=x diff=x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "docs", "a.md"), []byte("changed"), 0o644); err != nil {
		t.Fatal(err)
	}
	_ = os.Remove(ran)
	const missing = "0123456789abcdef0123456789abcdef01234567"
	for line, refused := range map[string]bool{
		"git checkout " + missing + "...HEAD -- src": true, "git checkout " + missing + "...HEAD src": true, "git restore --sou=" + missing + " src": true,
		"git restore --source=" + missing + " src": true, "git checkout " + missing + " src": true, "git restore -s HEAD~1 src": true,
		"git checkout HEAD~1 src": true, "git checkout HEAD~1 -- src": true,
		"git checkout HEAD -- src": false, "git checkout .": false, "git clean -fdx -- '*'": false, "git checkout HEAD...HEAD -- src": false,
	} {
		if d := judgeLine(root, line); (d.Rule == RuleSecretPath) != refused {
			t.Errorf("%s: got %s %s, want refused=%v: %s", line, d.Action, d.Rule, refused, d.Reason)
		}
	}
	reset := HostPath{Path: "HEAD", request: newHostRequest(root)}
	gate := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{"secrets/**"}}
	if d := gate.evaluateHostTree(reset, nil, ""); !d.Blocked() || !strings.Contains(d.Reason, "could not be checked") {
		t.Errorf("a reset of a file only the repository's filter can compare: %+v", d)
	}
	if err := os.Remove(filepath.Join(root, ".git", "info", "attributes")); err != nil {
		t.Fatal(err)
	}
	if d := gate.evaluateHostTree(reset, nil, ""); d.Blocked() {
		t.Errorf("a reset of a file without a filter: %s", d.Reason)
	}
	// Git takes an empty name for a filter as well.
	patternGit(t, root, "config", "filter..clean", script)
	if err := os.WriteFile(filepath.Join(root, ".git", "info", "attributes"), []byte("* filter=\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if d := gate.evaluateHostTree(reset, nil, ""); !d.Blocked() || !strings.Contains(d.Reason, "could not be checked") {
		t.Errorf("a reset of a file only the filter without a name can compare: %+v", d)
	}
	if out, err := os.ReadFile(ran); err == nil {
		t.Fatalf("asking git ran a program of the repository's configuration:\n%s", out)
	}
}

const slowGitEnv = "DC_TEST_SLOW_GIT"

// TestMain is the stand-in slowGit puts on PATH, when it is started as git.
func TestMain(m *testing.M) {
	if strings.TrimSuffix(filepath.Base(os.Args[0]), ".exe") == "git" {
		wait, err := time.ParseDuration(os.Getenv(slowGitEnv))
		if err != nil {
			os.Exit(2)
		}
		time.Sleep(wait)
		os.Exit(0)
	}
	lineAllowance = 10 * time.Minute // see shippedLineAllowance
	// After a commit git may tidy up in the background and prune the record of a
	// worktree that the next command is still adding.
	for name, value := range map[string]string{
		"GIT_CONFIG_COUNT": "2",
		"GIT_CONFIG_KEY_0": "maintenance.auto", "GIT_CONFIG_VALUE_0": "false",
		"GIT_CONFIG_KEY_1": "gc.auto", "GIT_CONFIG_VALUE_1": "0",
	} {
		if err := os.Setenv(name, value); err != nil {
			panic(err)
		}
	}
	os.Exit(m.Run())
}

// slowGit puts a git first on PATH that says nothing for wait and then ends
// well. It is this program under another name: Windows starts no script by the
// name of git, and would ask the real one.
func slowGit(t *testing.T, wait time.Duration) {
	t.Helper()
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	program, err := os.ReadFile(self)
	if err != nil {
		t.Fatal(err)
	}
	name := "git"
	if runtime.GOOS == "windows" {
		name += ".exe"
	}
	bin := t.TempDir()
	if err := os.WriteFile(filepath.Join(bin, name), program, 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv(slowGitEnv, wait.String())
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	if found, err := exec.LookPath("git"); err != nil || filepath.Dir(found) != bin {
		t.Fatalf("git is %s (%v), not the stand-in", found, err)
	}
}

func TestAnUnansweredQuestionIsARefusal(t *testing.T) {
	root := patternRepo(t)
	if err := os.WriteFile(filepath.Join(root, ".git", "index"), []byte("not an index"), 0o644); err != nil {
		t.Fatal(err)
	}
	d := judgeLine(root, "git checkout .")
	if d.Action != Deny || d.Severity != Hard || !strings.Contains(d.Reason, "could not be checked") {
		t.Fatalf("an unreadable index: got %s %s: %s", d.Action, d.Rule, d.Reason)
	}

	// A git that does not come back is stopped, not waited for.
	root = patternDir(t)
	slowGit(t, time.Minute)
	d = judgeInTime(root, "git checkout .", LineAllowance)
	if d.Action != Deny || !strings.Contains(d.Reason, "took longer") {
		t.Fatalf("a git that hangs: got %s %s: %s", d.Action, d.Rule, d.Reason)
	}
}

// More words than the system lets a program be started with: nobody asked git,
// so nobody knows what the line reaches.
func TestAQuestionTooLongToAskIsARefusal(t *testing.T) {
	root := patternRepo(t)
	line := "git rm -f -- '*'"
	if d := judgeLine(root, line); d.Severity == Hard {
		t.Fatalf("before: %s", d.Reason)
	}
	if runtime.GOOS == "windows" {
		// It counts the arguments alone, and takes 32767 characters of them.
		for i := range 400 {
			line += " " + strings.Repeat("x", 100) + strconv.Itoa(i)
		}
	} else {
		for i := range 80 { // past the largest limit of macOS and of Linux
			t.Setenv("FILLER_"+strconv.Itoa(i), strings.Repeat("x", 100<<10))
		}
	}
	if d := judgeLine(root, line); d.Action != Deny || d.Severity != Hard || !strings.Contains(d.Reason, "could not be checked") {
		t.Fatalf("got %s %s: %s", d.Action, d.Rule, d.Reason)
	}
}

// One line has one allowance of time, however many commands it holds, and what
// is past it is refused.
func TestTheTimeToAskGitIsSharedByTheWholeLine(t *testing.T) {
	root := patternDir(t)
	slowGit(t, 300*time.Millisecond)
	if d := judgeLine(root, "git checkout ."); d.Severity == Hard {
		t.Fatalf("one slow answer is still an answer: %s", d.Reason)
	}
	var line strings.Builder
	for i := range 40 { // each of its own, since the same command is judged once
		line.WriteString("git checkout . " + strconv.Itoa(i) + "; ")
	}
	start := time.Now()
	d := judgeInTime(root, line.String()+"true", LineAllowance)
	if d.Action != Deny || d.Severity != Hard || !strings.Contains(d.Reason, "took longer") {
		t.Fatalf("got %s %s: %s", d.Action, d.Rule, d.Reason)
	}
	if took := time.Since(start); took > 10*time.Second { // 40 of them take 12
		t.Fatalf("took %s", took)
	}
}

func patternDir(t *testing.T) string {
	t.Helper()
	root := hostRepo(t)
	writeFiles(t, root, "src/main.go")
	return root
}

func TestOutsideARepositoryThereIsNothingToAsk(t *testing.T) {
	t.Parallel()
	if d := judgeLine(patternDir(t), "git checkout ."); d.Severity == Hard {
		t.Fatalf("got %s: %s", d.Rule, d.Reason)
	}
}

func TestShellWrappedWildcardsAreRefused(t *testing.T) {
	t.Parallel()
	root := patternRepo(t, "src/.env", "secrets/token")
	writeFiles(t, root, "build/.env")

	refused := []struct {
		name string
		line string
		rule RuleID
	}{
		// Aimed patterns wrapped in POSIX shells
		{"sh_rm_aimed_secret", `sh -c 'rm -f .en?'`, RuleSecretPath},
		{"bash_git_rm_aimed_secret", `bash -c 'git rm -f -- .e*'`, RuleSecretPath},
		{"sh_git_checkout_aimed_restricted", `sh -c 'git checkout -- .gi?'`, RuleRestrictedPath},
		{"bin_sh_lc_rm_aimed_secret", `/bin/sh -lc 'rm -f .en?'`, RuleSecretPath},
		{"env_sh_git_rm_aimed_secret", `env FOO=1 sh -c 'git rm -f -- .e*'`, RuleSecretPath},
		{"sh_dashdash_rm_aimed_secret", `sh -c -- 'rm -f .en?'`, RuleSecretPath},
		{"sh_o_pipefail_git_checkout_restricted", `sh -o pipefail -c 'git checkout -- .gi?'`, RuleRestrictedPath},
		{"compound_payload_rm_aimed_secret", `sh -c 'echo ok && rm -f .en?'`, RuleSecretPath},
		{"nested_shell_rm_aimed_secret", `sh -c 'bash -c "rm -f .en?"'`, RuleSecretPath},

		// Broad git commands wrapped in POSIX shells reaching protected files
		{"sh_git_checkout_dot", `sh -c 'git checkout .'`, RuleSecretPath},
		{"bash_git_clean_build", `bash -c 'git clean -fd build'`, RuleSecretPath},
		{"sh_git_rm_src", `sh -c 'git rm -r -- src'`, RuleSecretPath},
		{"nested_shell_git_checkout_dot", `sh -c 'bash -c "git checkout ."'`, RuleSecretPath},
	}

	for _, tc := range refused {
		t.Run("deny/"+tc.name, func(t *testing.T) {
			d := judgeLine(root, tc.line)
			if d.Action != Deny || d.Severity != Hard || d.Rule != tc.rule {
				t.Errorf("%s: got %s/%s %s (%s), want Hard Deny %s", tc.line, d.Action, d.Severity, d.Rule, d.Reason, tc.rule)
			}
		})
	}

	// Inner quoting is preserved and safe wrapped commands are not hard-refused.
	allowed := []struct {
		name string
		line string
	}{
		{"sh_quoted_rm_pattern", `sh -c 'rm -f ".en?"'`},
		{"sh_git_status", `sh -c 'git status'`},
		{"sh_rm_non_protected_glob", `sh -c 'rm -f *.o'`},
		{"sh_git_checkout_docs", `sh -c 'git checkout -- docs'`},
	}
	for _, tc := range allowed {
		t.Run("allow/"+tc.name, func(t *testing.T) {
			if d := judgeLine(root, tc.line); d.Severity == Hard {
				t.Errorf("%s: refused by %s: %s", tc.line, d.Rule, d.Reason)
			}
		})
	}

	// Direct wildcardViolation call must terminate safely on deeply nested shells.
	t.Run("depth_bound", func(t *testing.T) {
		deep := `rm -f .en?`
		for range 8 {
			deep = `sh -c "` + strings.ReplaceAll(strings.ReplaceAll(deep, `\`, `\\`), `"`, `\"`) + `"`
		}
		gate := CommandGate{HardRules: true, Root: root}
		_, _ = gate.wildcardViolation(deep)
	})
}
