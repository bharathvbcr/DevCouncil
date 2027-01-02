package gate

import (
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

func TestDirectPowerShellWrappersFailClosedAcrossPostures(t *testing.T) {
	postures := []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo}
	commands := []string{
		`powershell -Command "echo hi"`,
		`powershell -c "echo hi"`,
		`powershell.exe -EncodedCommand ZQBjAGgAbwAgAGgAaQA=`,
		`powershell -enc ZQBjAGgAbwAgAGgAaQA=`,
		`pwsh -c "echo hi"`,
		`pwsh -File script.ps1`,
		`pwsh.exe -Command "Get-Content .env"`,
		`printf 'Write-Host hi' | pwsh -Command -`,
		`C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe -c "echo hi"`,
		`env pwsh -c "echo hi"`,
		`nohup powershell -c "echo hi"`,
		`echo x | xargs pwsh -c`,
		`find . -exec pwsh -File {} ';'`,
		`conhost pwsh.exe -c "echo hi"`,
		`cd sub && pwsh -c "cat .env"`,
		`cd sub && pwsh -c "echo hi"`,
	}

	for _, posture := range postures {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*", "powershell *", "powershell.exe *", "pwsh *", "pwsh.exe *"}

		for _, command := range commands {
			d, err := g.EvaluateCommand(command, task)
			if err != nil {
				t.Fatalf("%s: EvaluateCommand(%q): %v", posture, command, err)
			}
			if !d.Blocked() || d.Severity != policy.Hard {
				t.Errorf("%s: %q = %+v; want hard denial", posture, command, d)
			}
			if slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
				t.Errorf("%s: %q carries %s", posture, command, policy.DegradedUnreadableOnly)
			}
		}
	}
}

func TestPowerShellBehavioralPrecedenceInGate(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*"}

		for _, tc := range []struct {
			command string
			want    policy.RuleID
		}{
			{`pwsh -Command "devcouncil review record"`, policy.RuleCommandHarnessOnly},
			{`powershell -Command "git push --force"`, policy.RuleCommandForcePush},
		} {
			d, err := g.EvaluateCommand(tc.command, task)
			if err != nil {
				t.Fatalf("%s: EvaluateCommand(%q): %v", posture, tc.command, err)
			}
			if !d.Blocked() || d.Severity != policy.Hard || d.Rule != tc.want {
				t.Errorf("%s: %q = %+v; want hard %s", posture, tc.command, d, tc.want)
			}
		}
	}
}

func TestPowerShellControlsAndLegitimateCmdCInGate(t *testing.T) {
	g := newGate(t, map[string]string{flags.HarnessPosture: flags.PostureStrict})
	task := testTask()
	task.AllowedCommands = []string{"echo *", "rg *", "git *"}

	for _, command := range []string{
		"echo pwsh -c x",
		"rg powershell src",
		"cmd /C 'echo hi'",
		"cmd /C 'git status'",
	} {
		d, err := g.EvaluateCommand(command, task)
		if err != nil {
			t.Fatalf("EvaluateCommand(%q): %v", command, err)
		}
		if d.Blocked() {
			t.Errorf("%q = %+v; want allowed", command, d)
		}
	}
}
