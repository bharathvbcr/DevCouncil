//go:build unix

package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// The gate asks git itself in three places. Each question has a deadline and a
// limit on the answer, and one that ran into either is refused: a list that was
// not read to its end is not an empty list.

const (
	helperPidEnv  = "DC_TEST_HELPER_PID_FILE"
	helperStaying = `sleep 60 & echo $! > "$` + helperPidEnv + `"; `
	// helperLeaving starts a program that leaves git's process group and keeps
	// its output open, but not its error output, which os/exec would close both
	// for. It goes on only when that has happened.
	helperLeaving = `rm -f "$` + helperPidEnv + `"; "$DC_TEST_BINARY" -test.run='^TestAHelperThatLeavesItsGroup$' 2>/dev/null & ` +
		`while [ ! -s "$` + helperPidEnv + `" ]; do sleep 0.05; done; `
)

// TestAHelperThatLeavesItsGroup is not a test but the program above.
func TestAHelperThatLeavesItsGroup(t *testing.T) {
	file := os.Getenv(helperPidEnv)
	if file == "" || os.Getenv("DC_TEST_BINARY") == "" {
		t.Skip("run by a stand-in for git")
	}
	if _, err := syscall.Setsid(); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(file, []byte(strconv.Itoa(os.Getpid())), 0o600); err != nil {
		t.Fatal(err)
	}
	time.Sleep(time.Minute)
}

// standInGit puts script first on PATH as git; `real` in it is the real one.
// helper reports the process the script started.
func standInGit(t *testing.T, script string) (helper func() int) {
	t.Helper()
	real, err := exec.LookPath("git")
	if err != nil {
		t.Fatal(err)
	}
	bin := t.TempDir()
	pidFile := filepath.Join(bin, "helper")
	text := "#!/bin/sh\nreal() { exec '" + real + "' \"$@\"; }\n" + script + "\n"
	if err := os.WriteFile(filepath.Join(bin, "git"), []byte(text), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv(helperPidEnv, pidFile)
	t.Setenv("DC_TEST_BINARY", os.Args[0])
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	helper = func() int {
		raw, _ := os.ReadFile(pidFile)
		pid, _ := strconv.Atoi(strings.TrimSpace(string(raw)))
		return pid
	}
	t.Cleanup(func() {
		if pid := helper(); pid > 1 {
			_ = syscall.Kill(pid, syscall.SIGKILL)
		}
	})
	return helper
}

func waitUntilGone(t *testing.T, pid int) {
	t.Helper()
	if pid <= 1 {
		t.Fatal("the stand-in for git started no helper")
	}
	for end := time.Now().Add(20 * time.Second); time.Now().Before(end); time.Sleep(20 * time.Millisecond) {
		if syscall.Kill(pid, 0) != nil {
			return
		}
	}
	t.Errorf("the program git started (%d) is still running", pid)
}

func shortHostRequest(t *testing.T, limit time.Duration) {
	t.Helper()
	old := hostRequestTimeout
	t.Cleanup(func() { hostRequestTimeout = old })
	hostRequestTimeout = limit
}

func askAboutTree(root string) Decision {
	gate := FileGate{Root: root, HardRules: true, OrgForbiddenChanges: []string{"**/*.pem"}}
	return gate.EvaluateHostPath(HostPath{Path: "refs/gitpulse/turns/k/1", Op: dc.OpWrite, Role: HostPathTree}, nil)
}

func wantRefusal(t *testing.T, d Decision, rule RuleID, why string) {
	t.Helper()
	if d.Action != Deny || d.Severity != Hard || d.Rule != rule || !strings.Contains(d.Reason, why) {
		t.Errorf("want a refusal by %s that says %q, got %+v", rule, why, d)
	}
}

// unhurried is time enough for a busy machine to start the stand-in for git and
// what it starts.
const unhurried = 6 * time.Second

func TestAGitThatHangsIsStoppedWithWhatItStarted(t *testing.T) {
	t.Run("the files of a saved tree", func(t *testing.T) {
		r := newVerifyRepo(t)
		shortHostRequest(t, 2*time.Second)
		helper := standInGit(t, helperStaying+"exec sleep 60")
		wantRefusal(t, askAboutTree(r.main), RuleOrgForbiddenChange, "it took longer than 2s")
		waitUntilGone(t, helper())
	})
	t.Run("the files of a pattern", func(t *testing.T) {
		root := patternRepo(t)
		helper := standInGit(t, helperStaying+"exec sleep 60")
		wantRefusal(t, judgeInTime(root, "git checkout .", unhurried), RuleCommandEngineUnavailable, "ran out of time at asking git")
		waitUntilGone(t, helper())
	})
	t.Run("a repair", func(t *testing.T) {
		repo, worktree := relocatedWorktree(t)
		old := worktreeRepairTimeout
		t.Cleanup(func() { worktreeRepairTimeout = old })
		worktreeRepairTimeout = 2 * time.Second
		helper := standInGit(t, `case "$*" in *repair*) `+helperStaying+`exec sleep 60;; *) real "$@";; esac`)
		if got, ok := SameRegisteredWorktree(repo, worktree); ok {
			t.Errorf("a repair that did not finish was believed: %q", got)
		}
		waitUntilGone(t, helper())
	})
}

// Git is gone, and a program it started still has its output open. More could
// come, so what came is not the whole answer.
func TestAnAnswerAHelperStillHoldsOpenIsNotTheWholeAnswer(t *testing.T) {
	for name, start := range map[string]string{"in git's group": helperStaying, "outside it": helperLeaving} {
		t.Run(name, func(t *testing.T) {
			r, root := newVerifyRepo(t), patternRepo(t)
			shortHostRequest(t, 5*time.Second)
			helper := standInGit(t, start+`printf 'a.go\0'; exit 0`)
			for _, ask := range []struct {
				of   string
				rule RuleID
				why  string
				ask  func() Decision
			}{
				{"a saved tree", RuleOrgForbiddenChange, "could not be checked", func() Decision { return askAboutTree(r.main) }},
				// The wait for the rest ends with the time the line has.
				{"a pattern", RuleCommandEngineUnavailable, "ran out of time at asking git", func() Decision { return judgeInTime(root, "git checkout .", unhurried) }},
			} {
				began := time.Now()
				wantRefusal(t, ask.ask(), ask.rule, ask.why)
				if took := time.Since(began); took > 30*time.Second {
					t.Errorf("%s: the helper was waited for: %s", ask.of, took)
				}
				if pid := helper(); pid > 1 {
					_ = syscall.Kill(pid, syscall.SIGKILL)
				}
			}
		})
	}
}

// What is past the limit is not read, and what was read is not judged alone.
func TestAnAnswerPastTheLimitIsARefusal(t *testing.T) {
	r, root := newVerifyRepo(t), patternRepo(t)
	standInGit(t, `printf 'a.go\0b.go\0c.go\0'`)
	if d := askAboutTree(r.main); d.Blocked() {
		t.Fatalf("a list within the limit: %+v", d)
	}
	if d := judgeLine(root, "git checkout ."); d.Severity == Hard {
		t.Fatalf("a list within the limit: %+v", d)
	}
	oldTree, oldWildcard := hostTreeOutputCap, maxWildcardOutput
	t.Cleanup(func() { hostTreeOutputCap, maxWildcardOutput = oldTree, oldWildcard })
	// Exactly the answer is still the whole of it.
	hostTreeOutputCap = len("a.go\x00b.go\x00c.go\x00")
	if d := askAboutTree(r.main); d.Blocked() {
		t.Fatalf("a list of exactly the limit: %+v", d)
	}
	hostTreeOutputCap--
	maxWildcardOutput = 12
	wantRefusal(t, askAboutTree(r.main), RuleOrgForbiddenChange, "there are too many of them")
	wantRefusal(t, judgeLine(root, "git checkout ."), RuleSecretPath, "it reaches too many files")
}

func relocatedWorktree(t *testing.T) (repo, worktree string) {
	t.Helper()
	base := t.TempDir()
	before, after := filepath.Join(base, "before"), filepath.Join(base, "after")
	repo = filepath.Join(before, "repo")
	mustMkdir(t, repo)
	runPolicyTestGit(t, repo, "init", "-q")
	runPolicyTestGit(t, repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-q", "--allow-empty", "-m", "one")
	runPolicyTestGit(t, repo, "worktree", "add", "-q", "--no-relative-paths", "-b", "side", filepath.Join(before, "side"), "HEAD")
	if err := os.Rename(before, after); err != nil {
		t.Fatal(err)
	}
	return filepath.Join(after, "repo"), filepath.Join(after, "side")
}

// A machine too busy to say which git it has may say so later, and what one git
// says is no answer for another.
func TestOnlyAnAnswerAboutTheVersionIsKept(t *testing.T) {
	timeout := gitVersionTimeout
	t.Cleanup(func() { gitVersionTimeout = timeout })
	gitVersionTimeout = time.Second
	root := t.TempDir()
	supported := func() bool {
		t.Helper()
		git, err := findGit(t.Context(), root)
		if err != nil {
			t.Fatal(err)
		}
		return gitSupportsRelativeWorktreePaths(git)
	}
	path := os.Getenv("PATH")
	standInGit(t, "exec sleep 60")
	if supported() {
		t.Error("no answer was taken for a yes")
	}
	t.Setenv("PATH", path)
	gitVersionTimeout = timeout
	standInGit(t, "echo git version 2.48.0")
	if !supported() {
		t.Error("the answer that did not come was kept")
	}
	t.Setenv("PATH", path)
	standInGit(t, "echo git version 2.30.0")
	if supported() {
		t.Error("the answer of another git was used")
	}
}
