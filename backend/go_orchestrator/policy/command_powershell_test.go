package policy

import (
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// Every direct invocation of PowerShell (powershell, pwsh, powershell_ise, in
// any case, path/drive prefix, trailing dots/spaces/::$DATA, or behind
// wrappers/launchers/find -exec) fails closed with RuleCommandReparse and
// marks its writes opaque, with hard rules on or off.
var powerShellDirectInvocations = []string{
	`powershell -Command "echo hi"`,
	`powershell -c "echo hi"`,
	`powershell -EncodedCommand ZQBjAGgAbwAgAGgAaQA=`,
	`powershell -enc ZQBjAGgAbwAgAGgAaQA=`,
	`powershell -e ZQBjAGgAbwAgAGgAaQA=`,
	`powershell -File script.ps1`,
	`powershell -f script.ps1`,
	`powershell -NoP -NonI -W Hidden -Exec Bypass -Command "echo hi"`,
	`powershell script.ps1`,
	`powershell`,
	`powershell -`,
	`printf 'Write-Host hi' | powershell -Command -`,
	`powershell < script.ps1`,
	`powershell.exe -Command "echo hi"`,
	`POWERSHELL.EXE. -c "echo hi"`,
	`'powershell.exe ' -c "echo hi"`,
	`'POWERSHELL.EXE::$DATA' -c "echo hi"`,
	`C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -c "echo hi"`,
	`"C:\Windows\System32\WindowsPowerShell\v1.0\POWERSHELL.EXE" -c "echo hi"`,
	`c:/windows/system32/windowspowershell/v1.0/powershell.exe -enc ZQBjAGgAbwAgAGgAaQA=`,
	`pwsh -Command "echo hi"`,
	`pwsh -c "echo hi"`,
	`pwsh -EncodedCommand ZQBjAGgAbwAgAGgAaQA=`,
	`pwsh -enc ZQBjAGgAbwAgAGgAaQA=`,
	`pwsh -e ZQBjAGgAbwAgAGgAaQA=`,
	`pwsh -File script.ps1`,
	`pwsh -f script.ps1`,
	`pwsh -v`,
	`pwsh`,
	`pwsh.exe -Command "echo hi"`,
	`PWSH.EXE. -c "echo hi"`,
	`'pwsh.exe::$DATA' -c "echo hi"`,
	`/usr/local/bin/pwsh -c "echo hi"`,
	`powershell_ise script.ps1`,
	`powershell_ise.exe script.ps1`,
	`env pwsh -c "echo hi"`,
	`env.exe. powershell -c "echo hi"`,
	`nohup pwsh -c "echo hi"`,
	`echo x | xargs pwsh -c`,
	`echo x | xargs xargs xargs xargs xargs xargs xargs xargs xargs pwsh -c "echo hi"`,
	`find . -exec pwsh -File {} ';'`,
	`conhost powershell.exe -c "echo hi"`,
	`conhost.exe. pwsh -c "echo hi"`,
	`'conhost.exe::$DATA' pwsh -c "echo hi"`,
	`(pwsh -c "echo hi")`,
	`echo $(pwsh -c "echo hi")`,
}

func TestPowerShellDirectInvocationsFailClosed(t *testing.T) {
	root := t.TempDir()
	task := &dc.Task{
		ID: "TASK-PS",
		AllowedCommands: []string{
			"*", "powershell *", "powershell", "powershell.exe *",
			"pwsh *", "pwsh", "pwsh.exe *", "powershell_ise *",
			"echo *", "printf *", "find *", "xargs *", "nohup *", "env *", "conhost *",
		},
	}
	for _, hard := range []bool{true, false} {
		gate := CommandGate{HardRules: hard, Root: root}
		for _, command := range powerShellDirectInvocations {
			d := gate.EvaluateCommand(command, task)
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandReparse {
				t.Errorf("hard rules %v: %q = %s/%s/%s (%s); want hard %s",
					hard, command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandReparse)
			}
			if slices.Contains(d.Degraded, DegradedUnreadableOnly) {
				t.Errorf("hard rules %v: %q carries %s", hard, command, DegradedUnreadableOnly)
			}
			if marked := WithUnreadableOnly(d); slices.Contains(marked.Degraded, DegradedUnreadableOnly) {
				t.Errorf("hard rules %v: WithUnreadableOnly(%q) attached %s", hard, command, DegradedUnreadableOnly)
			}
		}
	}
	for _, command := range powerShellDirectInvocations {
		set, err := RedirectWrites(command)
		if err != nil || !set.Opaque || set.OpaqueReason == "" {
			t.Errorf("RedirectWrites(%q) = %+v, %v; want opaque with reason", command, set, err)
		}
		setRoot, err := RedirectWritesInRoot(command, root)
		if err != nil || !setRoot.Opaque || setRoot.OpaqueReason == "" {
			t.Errorf("RedirectWritesInRoot(%q) = %+v, %v; want opaque with reason", command, setRoot, err)
		}
	}
}

func TestPowerShellControlsAndLegitimateCmdC(t *testing.T) {
	root := t.TempDir()
	gate := CommandGate{HardRules: true, Root: root}
	task := &dc.Task{ID: "TASK-PS", AllowedCommands: []string{"echo *", "rg *", "git *"}}

	for _, command := range []string{
		"echo pwsh -c x",
		"rg powershell src",
		"echo powershell.exe",
		"cmd /C 'echo hi'",
		"cmd /C 'git status'",
	} {
		if d := gate.EvaluateCommand(command, task); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want allowed", command, d.Rule, d.Severity, d.Reason)
		}
		if set, err := RedirectWrites(command); err != nil || set.Opaque {
			t.Errorf("RedirectWrites(%q) = %+v, %v; want not opaque", command, set, err)
		}
		if set, err := RedirectWritesInRoot(command, root); err != nil || set.Opaque {
			t.Errorf("RedirectWritesInRoot(%q) = %+v, %v; want not opaque", command, set, err)
		}
	}
}

func TestPowerShellHardBehavioralPrecedence(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-PS", AllowedCommands: []string{"*"}}

	for _, tc := range []struct {
		command string
		want    RuleID
	}{
		{`pwsh -Command "devcouncil review record"`, RuleCommandHarnessOnly},
		{`powershell -Command "git push --force"`, RuleCommandForcePush},
	} {
		d := gate.EvaluateCommand(tc.command, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != tc.want {
			t.Errorf("%q = %s/%s/%s (%s); want hard %s",
				tc.command, d.Action, d.Rule, d.Severity, d.Reason, tc.want)
		}
	}
}

func TestPowerShellCompoundLineWidensTargetAndWithholdsMarker(t *testing.T) {
	root := t.TempDir()
	task := &dc.Task{ID: "TASK-PS", AllowedCommands: []string{"*"}}

	for _, hard := range []bool{true, false} {
		gate := CommandGate{HardRules: hard, Root: root}
		for _, command := range []string{
			`cd sub && pwsh -c "echo hi"`,
			`cd sub && pwsh -c "cat .env"`,
		} {
			d := gate.EvaluateCommand(command, task)
			if d.Action != Deny || d.Severity != Hard {
				t.Fatalf("hard=%v %q = %+v; want hard deny", hard, command, d)
			}
			if IsUnreadableRule(d.Rule) && d.Target != command {
				t.Errorf("hard=%v %q: Target = %q; want widened to full line %q", hard, command, d.Target, command)
			}
			if marked := WithUnreadableOnly(d); slices.Contains(marked.Degraded, DegradedUnreadableOnly) {
				t.Errorf("hard=%v %q: WithUnreadableOnly attached %s", hard, command, DegradedUnreadableOnly)
			}
		}
	}
}

func TestNamesPowerShellProgramReadsOnlyCommandPosition(t *testing.T) {
	for _, line := range []string{
		`powershell -c x`,
		`PWSH.EXE. -c x`,
		`C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -c x`,
		`powershell.exe::$DATA -c x`,
		`powershell_ise script.ps1`,
		`cd x && pwsh -c x`,
		`ls; pwsh`,
		`echo x | powershell`,
		`FOO=1 pwsh -c x`,
		`env -i pwsh`,
		`xargs -n 1 pwsh`,
		`conhost powershell.exe`,
		`find . -exec pwsh -File {} ';'`,
		`echo $(pwsh -c x)`,
		"echo `pwsh -c x`",
		`(pwsh -c x)`,
	} {
		if !NamesPowerShellProgram(line) {
			t.Errorf("%q: PowerShell is in command position; want it named", line)
		}
	}
	for _, line := range []string{
		`echo pwsh -c x`,
		`rg powershell src`,
		`ls pwsh`,
		`git log -- powershell`,
		`xargs grep pwsh`,
		`find . -name pwsh.exe`,
		`echo 'pwsh -c x'`,
		`echo $(ls pwsh)`,
		`(cd powershell && ls)`,
	} {
		if NamesPowerShellProgram(line) {
			t.Errorf("%q: PowerShell is only an argument; want it not named", line)
		}
	}
}
