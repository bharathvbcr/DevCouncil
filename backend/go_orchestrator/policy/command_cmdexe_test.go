package policy

import (
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// cmd.exe's /C runs a command string, the way sh -c does. GitPulse runs a
// worktree's setup command as `cmd /C <cmd>` on Windows and hands the gate the
// argv rendered as POSIX words (render_command: each argument single-quoted
// when it holds anything but a safe character, an embedded ' written '\''), so
// the command string reaches the gate as one quoted word. These tests pin the
// model: the string is split at &, &&, | and || and every command in it is
// judged by this same gate; whatever cmd.exe would read differently from the
// gate's reading is refused.

func cmdTestTask() *dc.Task {
	return &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"echo *", "exit *", "exit", "mytool *", "git *", "cat *", "cp *"}}
}

func TestCmdStringIsAdmittedWhenEveryCommandInItIs(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		// The line GitPulse's Windows CI refused.
		"cmd /C 'echo boom 1>&2 & exit 3'",
		"cmd.exe /S /C \"echo boom 1>&2 && exit 3\"",
		"CMD /d /s /c \"echo hi | exit 0\"",
		"Cmd.Exe /D /C 'exit 3'",
		// A quoted switch is the same argv element.
		"cmd '/C' 'exit 3'",
		"cmd /C 'echo boom 2>&1 || exit 1'",
		"cmd /C exit",
		// POSIX quoting of the outer word is read the way sh reads it.
		"cmd /C 'echo a'' & exit 3'",
		"cmd /C 'cat src/main.go'",
		"cmd /C 'git status'",
		"cmd /C 'cp a.txt b.txt'",
	} {
		d := gate.EvaluateCommand(command, cmdTestTask())
		if d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want it admitted, every command in the string is", command, d.Rule, d.Severity, d.Reason)
		}
	}
}

// The verdict is the commands', not the outer line's: an allowlist entry for
// cmd itself admits nothing it runs.
func TestCmdStringAdmissionComesFromTheCommandsInIt(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"cmd *", "echo *"}}
	for _, command := range []string{
		"cmd /C 'cat x'",
		"cmd /C 'echo hi & cat x'",
		"cmd /C 'echo hi | cat x'",
	} {
		d := gate.EvaluateCommand(command, task)
		if d.Action != Deny || d.Rule != RuleCommandNotAllowed {
			t.Errorf("%q = %s/%s (%s); want the inner command's command.not_allowed", command, d.Action, d.Rule, d.Reason)
		}
	}
	// With no lease, the line is refused as the commands in it are, and as
	// the same line under sh -c is: softly, for the missing lease.
	for _, command := range []string{
		"cmd /C 'echo boom 1>&2 & exit 3'",
		"echo boom 1>&2 & exit 3",
		"sh -c 'echo boom 1>&2; exit 3'",
	} {
		d := gate.EvaluateCommand(command, nil)
		if d.Action != Deny || d.Rule != RuleCommandNoLease || d.Severity != Soft {
			t.Errorf("no lease: %q = %s/%s/%s (%s); want soft command.no_lease", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
	}
}

// A command in the string that the gate refuses on its own is refused under
// its own rule inside cmd /C.
func TestCmdStringKeepsEachCommandsRefusal(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, c := range []struct {
		command string
		rule    RuleID
	}{
		{"cmd /C 'git push --force'", RuleCommandForcePush},
		{"cmd /C 'echo hi && git push --force origin main'", RuleCommandForcePush},
		{"cmd /S /C \"exit 0 || git push -f\"", RuleCommandForcePush},
		{"cmd /C 'mytool ../outside.txt'", RuleCommandOperandUnverifiable},
		{"cmd /C 'echo hi & mytool .git/config'", RuleCommandOperandUnverifiable},
		{"cmd /C 'cat .env'", RuleCommandSecretRead},
		// Refused as an unmodelled built-in until type became a reader (#71).
		{"cmd /C 'type .env'", RuleCommandSecretRead},
		{"cmd /C 'devcouncil review record --file r.json'", RuleCommandOperandUnverifiable},
	} {
		d := gate.EvaluateCommand(c.command, cmdTestTask())
		if d.Action != Deny || d.Rule != c.rule || d.Severity != Hard {
			t.Errorf("%q = %s/%s/%s (%s); want hard %s", c.command, d.Action, d.Rule, d.Severity, d.Reason, c.rule)
		}
	}
}

// What the gate cannot read the way cmd.exe reads it is refused, hard, under
// an unreadable rule, whatever the task allows.
func TestCmdStringRefusesWhatItCannotReadFaithfully(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "cmd *", "echo *", "exit *", "mytool *",
		"type *", "set *", "cd *", "sort *", "start *", "call *", "git *"}}
	for _, command := range []string{
		// Switches other than /S and /D before /C, /K, and shapes that are not
		// exactly one command string after /C.
		"cmd /K 'echo hi'",
		"cmd /k echo",
		"cmd /Q /C 'echo hi'",
		"cmd /V:ON /C 'echo hi'",
		"cmd /C/S 'echo hi'",
		"cmd /S/C 'echo hi'",
		"cmd /cecho",
		"cmd /C",
		"cmd /C echo hi",
		"cmd /C 'echo hi' 2>&1",
		"cmd /C 'echo hi' > out.txt",
		"X=1 cmd /C 'echo hi'",
		"env cmd /C 'echo hi'",
		"/c/windows/system32/cmd.exe /C 'echo hi'",
		"cmd /C \"$X\"",
		"cmd /C \"echo $(date)\"",
		// cmd.exe's own metacharacters.
		"cmd /C 'echo a^& mytool ../x'",
		"cmd /C 'echo %PATH%'",
		"cmd /C 'echo %X'",
		"cmd /C 'echo !X!'",
		"cmd /C '(echo a & exit 1)'",
		"cmd /C 'echo a)'",
		"cmd /C 'echo \"a ^\" b\"'",
		// Quotes cmd.exe reads differently, or not at all.
		"cmd /C 'echo \"a & exit 1'",
		"cmd /C 'echo a\" & exit 1'",
		"cmd /C \"echo 'a & mytool ../x'\"",
		"cmd /C 'echo \"\"'",
		"cmd /C 'mytool \"a\"\"b\"'",
		// Characters sh reads and cmd.exe does not.
		"cmd /C 'mytool ..\\outside'",
		"cmd /C 'echo a; mytool ../x'",
		"cmd /C 'echo $HOME'",
		"cmd /C 'echo `date`'",
		"cmd /C 'echo a #b'",
		"cmd /C 'mytool *'",
		"cmd /C 'mytool a?'",
		"cmd /C 'mytool ~/x'",
		"cmd /C 'mytool {a,b}'",
		"cmd /C 'mytool [ab]'",
		"cmd /C 'mytool C:/Windows/x'",
		"cmd /C 'echo a\nmytool ../x'",
		"cmd /C 'echo caf\u00e9'",
		// Operators sh and cmd.exe read differently.
		"cmd /C 'echo a &> out.txt'",
		"cmd /C 'echo a >| out.txt'",
		"cmd /C 'mytool << x'",
		"cmd /C 'mytool <> x'",
		"cmd /C 'echo a >&x'",
		"cmd /C 'echo a >&12'",
		"cmd /C 'echo a2>out.txt'",
		"cmd /C 'echo a |& exit 1'",
		"cmd /C 'echo a & & exit 1'",
		"cmd /C 'echo a &'",
		"cmd /C '& echo a'",
		"cmd /C '|| exit 1'",
		"cmd /C 'echo a &&& exit 1'",
		"cmd /C ''",
		"cmd /C '   '",
		"cmd /C '> out.txt echo a'",
		// Command words cmd.exe reads differently: built-ins, names it splits,
		// case, and a second cmd.
		"cmd /C '@git push'",
		"cmd /C 'set PATH=x & mytool'",
		"cmd /C 'cd .. & mytool x'",
		"cmd /C 'cd.. & mytool x'",
		"cmd /C 'echo.'",
		"cmd /C 'echo/x'",
		"cmd /C 'exit.exe'",
		"cmd /C 'cp.exe a.txt b.txt'",
		"cmd /C 'git.exe push --force'",
		"cmd /C 'mytool.cmd x'",
		// , and = split a batch script's parameters.
		"cmd /C 'mytool a,../x'",
		"cmd /C 'mytool .git=foo'",
		"cmd /C 'mytool --out=../x'",
		"cmd /C 'start mytool'",
		"cmd /C 'call mytool'",
		"cmd /C 'sort /O ../out in.txt'",
		"cmd /C 'xcopy payload git.cmd'",
		"cmd /C 'robocopy src dst file.txt'",
		"cmd /C 'certutil -decode a.b64 git.cmd'",
		"cmd /C 'makecab a.txt git.cmd'",
		"cmd /C 'mytool src/main.go x+y -o-'",
		"cmd /C 'del x'",
		"cmd /C 'Mytool x'",
		"cmd /C 'GIT status'",
		"cmd /C '\"mytool\" x'",
		"cmd /C 'cmd /C \"echo hi\"'",
		"cmd /C 'echo hi & cmd.exe /C exit'",
		"cmd /C 'echo hi | CMD'",
	} {
		d := gate.EvaluateCommand(command, task)
		if d.Action != Deny || d.Severity != Hard || !IsUnreadableRule(d.Rule) {
			t.Errorf("%q = %s/%s/%s (%s); want a hard unreadable refusal", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
		// Refused for what the gate read, not because a switch was misread
		// as a path, which is how every cmd line used to be refused.
		if strings.Contains(d.Reason, "a path outside the repository (`/") {
			t.Errorf("%q was refused by reading a cmd.exe switch as a path: %s", command, d.Reason)
		}
		t.Logf("%-50q %s: %.160s", command, d.Rule, d.Reason)
	}
}

// The files a command in the string writes are the line's writes: the redirect
// rung reads them as it reads the line's own.
func TestRedirectWritesReadInsideCmdString(t *testing.T) {
	for _, c := range []struct {
		command string
		targets []string
	}{
		{"cmd /C 'echo x > out.txt'", []string{"out.txt"}},
		{"cmd /S /C \"echo x >> logs/a.log & exit 1\"", []string{"logs/a.log"}},
		{"cmd /C 'echo x 2> ../err.log'", []string{"../err.log"}},
		{"cmd /C 'echo boom 1>&2 & exit 3'", nil},
		{"cmd /C 'cp a.txt b.txt'", []string{"b.txt"}},
	} {
		set, err := RedirectWrites(c.command)
		if err != nil {
			t.Fatalf("%q: %v", c.command, err)
		}
		if set.Opaque || !slices.Equal(set.Targets, c.targets) {
			t.Errorf("%q: targets %q opaque %v; want %q, not opaque", c.command, set.Targets, set.Opaque, c.targets)
		}
	}
	// A command string the gate cannot read writes files nobody named.
	for _, command := range []string{
		"cmd /K 'echo x > out.txt'",
		"cmd /C 'echo %X% > out.txt'",
		"cmd /C 'echo x > a^b'",
		"cmd /Q /C 'echo x > out.txt'",
		// A " is a quote to cmd.exe and a literal to the program it runs.
		"cmd /C 'echo \"x > y\"'",
		// cmd with no command string reads its commands from its input, which
		// the line does not show: it is refused and its writes are opaque,
		// though it used to be read here as an ordinary program writing out.
		"cmd > out 2>&1",
		"cmd /home/cfg/x > /kfile",
		// Unmodelled programs inside cmd /C are refused and opaque.
		"cmd /C 'xcopy payload git.cmd'",
		"cmd /C 'robocopy src dst file.txt'",
		"cmd /C 'certutil -decode a.b64 git.cmd'",
		"cmd /C 'makecab a.txt git.cmd'",
		"cmd /C 'mytool src/main.go'",
	} {
		set, err := RedirectWrites(command)
		if err != nil {
			t.Fatalf("%q: %v", command, err)
		}
		if !set.Opaque || set.OpaqueReason == "" {
			t.Errorf("%q: %+v; want it opaque, with the reason", command, set)
		}
	}
}

// Control: sh -c is not changed by the cmd model. Its command string is still
// read only by the rungs that read text (git safety, harness-only), and its
// redirections are still the documented residual (gate/zadv_prompt_input_test.go).
func TestShDashCIsUnchangedByTheCmdModel(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-SH", AllowedCommands: []string{"sh *"}}
	for _, c := range []struct {
		command string
		action  Action
		rule    RuleID
	}{
		{"sh -c 'echo boom 1>&2; exit 3'", Allow, RuleNone},
		{"sh -c 'mytool ../x'", Allow, RuleNone},
		{"sh -c 'git push --force'", Deny, RuleCommandForcePush},
		{"sh -c 'devcouncil review record'", Deny, RuleCommandHarnessOnly},
	} {
		d := gate.EvaluateCommand(c.command, task)
		if d.Action != c.action || d.Rule != c.rule {
			t.Errorf("%q = %s/%s (%s); want %s/%s", c.command, d.Action, d.Rule, d.Reason, c.action, c.rule)
		}
	}
	set, err := RedirectWrites("sh -c 'echo x > out.txt'")
	if err != nil || set.Opaque || len(set.Targets) != 0 {
		t.Errorf("sh -c redirect: %+v, %v; want no targets, not opaque", set, err)
	}
}
