package policy

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// The read-only argument rung used to report every refusal as
// command.bypass_flag, a rule that names the verification-bypass flags
// (--no-verify, --no-gpg-sign). `git log -1 --format=%s "$b"` was refused as
// [command.bypass_flag], which told the user they had tried to skip a hook
// when they had only written an argument the gate cannot read. The rung has
// its own rule now; these tests pin the label as well as the refusal.

func TestReadOnlyGitArgumentRefusalsCarryTheirOwnRule(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	for _, command := range []string{
		"git log -1 --format=%s $(pick)",
		"b=.env; git show HEAD:$b",
		"git diff --output=x",
		"git diff --no-index a b",
		"git show HEAD:.env",
		"git -c core.pager=x diff",
		"git diff ../outside",
	} {
		for name, task := range map[string]*dc.Task{"no lease": nil, "lease": readOnlyTask()} {
			d := gate.EvaluateCommand(command, task)
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandGitReadArgument {
				t.Errorf("%s: %q = %s/%s/%s (%s); want deny/hard/%s",
					name, command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandGitReadArgument)
			}
		}
	}
}

func TestVerificationBypassFlagsKeepTheirRule(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	for _, command := range []string{"git commit --no-gpg-sign -m x", "git commit -m x --no-gpg-sign"} {
		d := gate.EvaluateCommand(command, readOnlyTask())
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandBypassFlag {
			t.Errorf("%q = %s/%s/%s; want deny/hard/%s", command, d.Action, d.Severity, d.Rule, RuleCommandBypassFlag)
		}
	}
}

// Orientation agents write constantly, read to its end and passed (owner
// decision, 2026-10-24): an unbound variable as a revision or path, a `-c`
// that only changes presentation or skips hooks, a GIT_* that only changes
// paging or points at an index inside the root. A `-c` that runs a program,
// and an option a variable spells, stay refused.
func TestCommonReadOnlyGitOrientationPasses(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	for _, command := range []string{
		"git log --oneline main..$b",
		"git log --oneline -1 $b",
		`git log -1 --format=%s "$b"`,
		"git show $c:README.md",
		"git -c core.pager=cat log --oneline -1",
		"git -c core.quotepath=off status --short",
		`git -c "core.pager=less -R" diff`,
		"git -c color.ui=always diff --stat",
		"GIT_PAGER=cat git log -3",
		"GIT_INDEX_FILE=build/rank.index git diff --cached --stat HEAD",
		"for b in main dev; do git log --oneline -1 $b; done",
	} {
		if d := gate.EvaluateCommand(command, readOnlyTask()); d.Rule == RuleCommandGitReadArgument {
			t.Errorf("%q refused as %s: %s", command, d.Rule, d.Reason)
		}
	}
	for _, command := range []string{
		"git -c core.pager=rm diff",
		"git -c diff.external=x diff",
		"git -c core.sshCommand=x log",
		"git -c alias.log=!sh log",
		"git -c $K=v log",
		"GIT_EXTERNAL_DIFF=x git diff",
		"GIT_INDEX_FILE=../elsewhere git diff --cached",
		"GIT_PAGER=sh git log",
		"git diff --$X",
	} {
		if d := gate.EvaluateCommand(command, readOnlyTask()); d.Rule != RuleCommandGitReadArgument {
			t.Errorf("%q = %s/%s (%s); want %s", command, d.Action, d.Rule, d.Reason, RuleCommandGitReadArgument)
		}
	}
}

// Managed git hooks enforce secret scanning at commit, push, and ref-update
// boundaries, so every hook-bypass vector is a hard command.bypass_flag denial.
func TestHookBypassVectorsAreBlocked(t *testing.T) {
	blocked := []string{
		"git commit --no-verify -m x",
		"git push --no-verify --dry-run origin feature",
		`git commit "--no-verify" -m x`,
		`git commit --no-'v'erify -m x`,
		"git commit -n -m x",
		"git commit -anm x",
		"git commit -an",
		"git -C . commit -n -m x",
		"git -c core.hooksPath=/dev/null commit -m x",
		"git -c core.hooksPath=/dev/null log -1 --oneline",
		"git -c CORE.HOOKSPATH=/tmp/empty push origin feat",
		"git --config-env=core.hooksPath=X commit -m x",
		"git config core.hooksPath /dev/null",
		"git config --local user.name bob",
		"git config --unset core.hooksPath",
		"git config --edit",
		"git config set user.name bob",
		"unset GIT_CONFIG_PARAMETERS",
		"GIT_CONFIG_PARAMETERS= git commit -m x",
		"env -u GIT_CONFIG_PARAMETERS git commit -m x",
		"GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath git commit -m x",
		"env -i git commit -m x",
		"git update-ref HEAD HEAD~1",
		"git -C . update-ref refs/heads/main HEAD",
		"git send-pack origin HEAD:refs/heads/feat",
		"git commit-tree HEAD^{tree} -m x",
		"git fast-import",
	}
	for _, command := range blocked {
		d := GitSafety(command)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandBypassFlag {
			t.Errorf("GitSafety(%q) = %s/%s/%s (%s); want deny/hard/%s",
				command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandBypassFlag)
		}
	}

	allowed := []string{
		"git commit -m x",
		"git commit -am 'nice message'",
		"git commit -m '-n'",
		"git log -n 5",
		"git clean -n",
		"git add -n .",
		"git config --get user.name",
		"git config --list",
		"git config -l",
		"git config user.name",
		"git push --dry-run origin feature",
	}
	for _, command := range allowed {
		if d := GitSafety(command); d.Action == Deny {
			t.Errorf("GitSafety(%q) = deny %s: %s; want allowed", command, d.Rule, d.Reason)
		}
	}
	if d := GitSafety("git push --no-verify origin feature"); d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandBypassFlag {
		t.Errorf("a non-dry-run push with --no-verify must refuse as a hard %s before the soft %s rule is reached, got %s/%s/%s", RuleCommandBypassFlag, RuleCommandRemotePush, d.Action, d.Severity, d.Rule)
	}
}

// A substituted read-only git command is judged by the same rung, and
// judgeSubstitutions returns the inner refusal under its own rule.
func TestSubstitutedReadOnlyGitArgumentReportsTheReadRule(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	for _, command := range []string{"$(git log --output=x)", `echo "$(git log -1 --format=%s --output=x)"`} {
		d := gate.EvaluateCommand(command, readOnlyTask())
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandGitReadArgument {
			t.Errorf("%q = %s/%s/%s (%s); want deny/hard/%s",
				command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandGitReadArgument)
		}
	}
}

func TestGitReadArgumentIsHardButNotUnreadable(t *testing.T) {
	if SeverityOf(RuleCommandGitReadArgument) != Hard {
		t.Errorf("%s severity = %s, want hard", RuleCommandGitReadArgument, SeverityOf(RuleCommandGitReadArgument))
	}
	if !IsCommandRule(RuleCommandGitReadArgument) {
		t.Errorf("%s is not classified as a command rule", RuleCommandGitReadArgument)
	}
	// A host that softens unreadable refusals (policy.unreadable_only) must not
	// be able to soften `git diff --output=x`: the rung read the argument to
	// its end and refused what it says.
	if IsUnreadableRule(RuleCommandGitReadArgument) {
		t.Errorf("%s must not be in the unreadable class", RuleCommandGitReadArgument)
	}
}

func TestClosedGitSubcommandAllowlistRefusesUnmodelledAndAliases(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	broadTask := &dc.Task{ID: "t1", AllowedCommands: []string{"git *", "env *"}}

	for _, tc := range []struct {
		command string
		wantSub string
	}{
		{"git -c alias.p='!cat .env' p", "p"},
		{"git p", "p"},
		{"git fast-export HEAD -- .env", "fast-export"},
		{"git diff-tree -p HEAD", "diff-tree"},
		{"git diff-files -p", "diff-files"},
		{"git diff-index -p HEAD", "diff-index"},
		{"git reflog -p", "reflog"},
		{"git stash show -p", "stash"},
		{"git stash pop", "stash"},
		{"git config --list", "config"},
		{"git read-tree HEAD", "read-tree"},
		{"git am p.patch", "am"},
		{"git difftool HEAD", "difftool"},
		{"git archive HEAD .env", "archive"},
		{"git format-patch -1 HEAD", "format-patch"},
		{"env git fast-export HEAD", "fast-export"},
	} {
		for name, task := range map[string]*dc.Task{"no lease": nil, "git * lease": broadTask} {
			d := gate.EvaluateCommand(tc.command, task)
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandGitReadArgument {
				t.Errorf("%s: %q = %s/%s/%s (%s); want deny/hard/%s",
					name, tc.command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandGitReadArgument)
				continue
			}
			if !strings.Contains(d.Reason, tc.wantSub) {
				t.Errorf("%s: %q reason %q does not name unmodelled subcommand %q",
					name, tc.command, d.Reason, tc.wantSub)
			}
		}
	}

	// Hook-path config writes and raw ref plumbing are refused one rung
	// earlier, as command.bypass_flag (hook-bypass blocks, #238).
	for _, command := range []string{
		"git config core.hooksPath ./hooks",
		"git update-ref HEAD HEAD",
	} {
		for name, task := range map[string]*dc.Task{"no lease": nil, "git * lease": broadTask} {
			d := gate.EvaluateCommand(command, task)
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandBypassFlag {
				t.Errorf("%s: %q = %s/%s/%s (%s); want deny/hard/%s",
					name, command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandBypassFlag)
			}
		}
	}
}

func TestGitGlobalOptionsAndEnvCheckedAcrossAllAllowlistedSubcommands(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	broadTask := &dc.Task{ID: "t1", AllowedCommands: []string{"git *", "env *"}}

	// Any core.hooksPath override, the null device included, and any
	// GIT_CONFIG_* override are refused one rung earlier as
	// command.bypass_flag (hook-bypass blocks, #238).
	refusedAsHookBypass := []string{
		"git -c core.hooksPath=./hooks status",
		"git -c core.hooksPath=.githooks commit -m x",
		"git -c core.hooksPath=.husky add a.go",
		"git -c CORE.HOOKSPATH=./hooks status",
		"git -c core.hooksPath status",
		"git -c core.hooksPath=/dev/null/../hooks status",
		"git -c core.hooksPath=/dev/null status",
		"git -c core.hooksPath=NUL status",
		"git -c core.hooksPath=/dev/null commit -m x",
		"GIT_CONFIG_COUNT=0 git commit -m x",
	}
	for _, command := range refusedAsHookBypass {
		d := gate.EvaluateCommand(command, broadTask)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandBypassFlag {
			t.Errorf("%q = %s/%s/%s (%s); want deny/hard/%s",
				command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandBypassFlag)
		}
	}

	refused := []string{
		// Non-false core.fsmonitor must be refused.
		"git -c core.fsmonitor=./evil.sh status",
		"git -c core.fsmonitor=true status",
		// Unsafe -c and global options on non-read-only allowlisted subcommands.
		"git -c core.sshCommand='sh -c id' fetch",
		"git -c core.sshCommand='sh -c id' pull",
		"git -c core.sshCommand='sh -c id' push origin feat",
		"git -c core.editor=./evil.sh commit -m x",
		"git -c core.pager=sh branch",
		"git -c diff.external=./evil.sh blame a.go",
		"git --exec-path=/tmp status",
		"git --exec-path=/tmp commit -m x",
		"git --config-env=core.sshCommand=X fetch",
		// Unsafe GIT_* environment variables on non-read-only allowlisted subcommands.
		"GIT_SSH_COMMAND='sh -c id' git fetch",
		"GIT_EXTERNAL_DIFF=./evil.sh git commit -m x",
		"GIT_EDITOR=./evil.sh git commit",
		"GIT_EXEC_PATH=/tmp git add a.go",
		"GIT_CONFIG_GLOBAL=/tmp/cfg git commit -m x",
		"GIT_DIR=/etc git branch",
		"env GIT_SSH_COMMAND='sh -c id' git push origin feat",
	}
	for _, command := range refused {
		d := gate.EvaluateCommand(command, broadTask)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandGitReadArgument {
			t.Errorf("%q = %s/%s/%s (%s); want deny/hard/%s",
				command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandGitReadArgument)
		}
	}

	// core.fsmonitor=false remains allowed.
	for _, command := range []string{
		"git -c core.fsmonitor=false status",
		"git --version",
		"git version",
	} {
		d := gate.EvaluateCommand(command, broadTask)
		if d.Action != Allow {
			t.Errorf("%q = %s/%s (%s); want allow", command, d.Action, d.Rule, d.Reason)
		}
	}
	if d := gate.EvaluateCommand("GIT_AUTHOR_NAME=Alice GIT_AUTHOR_EMAIL=a@example.com git commit -m x", broadTask); d.Rule == RuleCommandGitReadArgument {
		t.Errorf("safe GIT_AUTHOR_* commit refused as %s: %s", d.Rule, d.Reason)
	}
}

func TestAllowlistedGitSubcommandsAndSecretContentChecks(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: readOnlyRoot(t)}
	broadTask := &dc.Task{ID: "t1", AllowedCommands: []string{"git *"}}

	// Required read-only orientation and standard editing subcommands stay allowed.
	for _, command := range []string{
		"git status",
		"git diff --stat",
		"git log -n 5 --oneline",
		"git show HEAD:a.go",
		"git branch -a",
		"git rev-parse HEAD",
		"git ls-files",
		"git blame a.go",
		"git add a.go",
		"git commit -m 'update a.go'",
		"git checkout main",
		"git restore a.go",
		"git switch main",
		"git fetch origin",
		"git pull origin feature",
		"git merge feature",
		"git rebase main",
	} {
		d := gate.EvaluateCommand(command, broadTask)
		if d.Action != Allow {
			t.Errorf("%q = %s/%s (%s); want allow", command, d.Action, d.Rule, d.Reason)
		}
	}

	// An ungranted push is admitted by the allowlist and then denied by the
	// remote-push rule (#197), never by the closed git subcommand allowlist.
	if d := gate.EvaluateCommand("git push origin feature", broadTask); d.Action != Deny || d.Rule != RuleCommandRemotePush {
		t.Errorf("%q = %s/%s (%s); want deny/%s", "git push origin feature", d.Action, d.Rule, d.Reason, RuleCommandRemotePush)
	}

	// Allowlisted content-printing subcommands must still refuse credential operands.
	for _, command := range []string{
		"git cat-file -p HEAD:.env",
		"git grep SECRET -- .env",
		"git blame .env",
		"git annotate .env",
		"git ls-tree HEAD .env",
	} {
		d := gate.EvaluateCommand(command, broadTask)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandSecretRead {
			t.Errorf("%q = %s/%s/%s (%s); want deny/hard/%s",
				command, d.Action, d.Severity, d.Rule, d.Reason, RuleCommandSecretRead)
		}
	}
}
