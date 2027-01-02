package policy

import (
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// Every invocation of the cmd program is the cmd model's to judge, not only
// the ones that spell /C or /K. Anything but exactly `cmd [/S] [/D] /C <one
// word>` is refused hard, with hard rules on or off, and its writes are
// opaque: cmd.exe reads /R as /C, strips a trailing dot from its own name,
// finds a switch inside a word, and runs whatever arrives on its stdin.
var cmdUnmodelledInvocations = []string{
	"cmd /R 'echo x > ../out'",
	"cmd /r 'echo hi'",
	"cmd.exe. /C 'echo hi'",
	"'cmd.exe ' /C 'echo hi'",
	"'CMD.EXE::$DATA' /C 'echo hi'",
	"cmd x/C 'echo hi'",
	"cmd < script.txt",
	"printf 'del x' | cmd",
	"cmd > out 2>&1",
	"cmd",
	"echo hi && cmd /Q",
	"c:/windows/system32/cmd.exe /C 'echo hi'",
	`C:\Windows\System32\cmd.exe /C 'echo hi'`,
	`"C:\Windows\System32\CMD.EXE" /C 'echo hi'`,
	"env cmd /C 'echo hi'",
	"nohup cmd /C 'echo hi'",
	"find . -exec cmd /C 'echo hi' ';'",
	"echo x | xargs cmd /C",
	"echo x | xargs xargs xargs xargs xargs xargs xargs xargs xargs cmd /C 'echo hi'",
	"conhost.exe. cmd /C 'echo hi'",
	`'conhost.exe::$DATA' cmd /C 'echo hi'`,
	`C:\Windows\System32\conhost.exe. cmd /C 'echo hi'`,
	"env.exe. cmd /C 'echo hi'",
}

func TestCmdModelOwnsEveryInvocationOfCmd(t *testing.T) {
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "cmd *", "cmd", "echo *", "printf *",
		"find *", "xargs *", "nohup *", "env *"}}
	for _, hard := range []bool{true, false} {
		gate := CommandGate{HardRules: hard, Root: t.TempDir()}
		for _, command := range cmdUnmodelledInvocations {
			d := gate.EvaluateCommand(command, task)
			if d.Action != Deny || d.Severity != Hard || !IsUnreadableRule(d.Rule) {
				t.Errorf("hard rules %v: %q = %s/%s/%s (%s); want a hard refusal", hard, command, d.Action, d.Rule, d.Severity, d.Reason)
			}
			if slices.Contains(d.Degraded, DegradedUnreadableOnly) {
				t.Errorf("hard rules %v: %q carries %s", hard, command, DegradedUnreadableOnly)
			}
		}
	}
	for _, command := range cmdUnmodelledInvocations {
		set, err := RedirectWrites(command)
		if err != nil || !set.Opaque || set.OpaqueReason == "" {
			t.Errorf("%q: %+v, %v; want its writes opaque, with the reason", command, set, err)
		}
	}
	// A word that only names cmd, outside command position, is not a run of it.
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	control := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"echo *", "rg *"}}
	for _, command := range []string{"echo cmd /C x", "rg cmd src", "echo cmd.exe"} {
		if d := gate.EvaluateCommand(command, control); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); it does not run cmd", command, d.Rule, d.Severity, d.Reason)
		}
		if set, err := RedirectWrites(command); err != nil || set.Opaque {
			t.Errorf("%q: %+v, %v; want it not opaque", command, set, err)
		}
	}
}

// Spawners (Rust std, libuv, Go) write a " inside an argument as \", which
// cmd.exe reads as a quote toggle and the target program's C runtime reads as
// a literal quote, splitting the span at its spaces: the program is handed
// arguments the gate never judged. So a command string may hold no ".
func TestCmdStringRefusesDoubleQuotes(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "cp *", "echo *", "exit *", "mytool *"}}
	for _, command := range []string{
		`cmd /C 'cp "a/b -t ../../outside c" src.txt'`,
		`cmd /C 'echo "a & b" & exit 1'`,
		`cmd /C 'mytool "--flag=value,x"'`,
		`cmd /S /C "echo \"x\""`,
	} {
		d := gate.EvaluateCommand(command, task)
		if d.Action != Deny || d.Severity != Hard || !strings.Contains(d.Reason, "\"") {
			t.Errorf("%q = %s/%s/%s (%s); want a hard refusal naming the quote", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
		if set, err := RedirectWrites(command); err != nil || !set.Opaque {
			t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
		}
	}
}

// Unmodelled Windows writers and arbitrary custom tools inside cmd /C are
// refused hard with RuleCommandOperandUnverifiable and marked opaque for
// RedirectWrites/RedirectWritesInRoot, directing the caller to run them
// directly without cmd /C.
func TestCmdStringRefusesWindowsWriters(t *testing.T) {
	root := t.TempDir()
	gate := CommandGate{HardRules: true, Root: root}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "expand *", "replace *",
		"xcopy *", "robocopy *", "certutil *", "makecab *", "mytool *"}}
	for _, command := range []string{
		"cmd /C 'expand a.cab internal/other.go'",
		"cmd /C 'replace a.txt src'",
		"cmd /C 'xcopy payload git.cmd'",
		"cmd /C 'robocopy src dst git.cmd'",
		"cmd /C 'certutil -decode a.b64 git.cmd'",
		"cmd /C 'makecab a.txt git.cmd'",
		"cmd /C 'mytool src/main.go'",
	} {
		d := gate.EvaluateCommand(command, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandOperandUnverifiable {
			t.Errorf("%q = %s/%s/%s (%s); want hard %s", command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandOperandUnverifiable)
		}
		if !strings.Contains(d.Reason, "without cmd /C") {
			t.Errorf("%q reason %q does not tell the caller to run without cmd /C", command, d.Reason)
		}
		if set, err := RedirectWritesInRoot(command, root); err != nil || !set.Opaque || set.OpaqueReason == "" {
			t.Errorf("%q: %+v, %v; want RedirectWritesInRoot opaque with reason", command, set, err)
		}
	}
}

// Nested PowerShell invocations inside cmd /C can carry encoded or arbitrary
// scripts that the gate does not model, so they are refused hard with
// RuleCommandReparse and marked opaque for RedirectWrites.
func TestCmdStringRefusesNestedPowerShell(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "pwsh *", "powershell *", "echo *"}}
	for _, command := range []string{
		"cmd /C 'pwsh -e ZQBjAGgAbwAgAGgAaQA'",
		"cmd /C 'powershell -enc ZQBjAGgAbwAgAGgAaQA'",
		"cmd /C 'pwsh.exe -c echo'",
		"cmd /C 'powershell.exe -Command echo'",
		"cmd /C 'echo hi & pwsh -e ZQBjAGgAbwAgAGgAaQA'",
		"cmd /C 'PWSH -e ZQBjAGgAbwAgAGgAaQA'",
	} {
		d := gate.EvaluateCommand(command, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandReparse {
			t.Errorf("%q = %s/%s/%s (%s); want hard %s", command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandReparse)
		}
		if set, err := RedirectWrites(command); err != nil || !set.Opaque {
			t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
		}
	}
	// Non-command-position mentions of pwsh are neither claimed by the cmd model
	// nor treated as direct PowerShell invocations.
	if set, err := RedirectWrites("echo pwsh -v"); err != nil || set.Opaque {
		t.Errorf("non-command-position pwsh: %+v, %v; want not opaque", set, err)
	}
}
