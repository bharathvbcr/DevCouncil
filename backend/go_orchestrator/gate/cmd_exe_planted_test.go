package gate

import (
	"os"
	"path/filepath"
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// A program planted in the gate's root, or one the command string writes, is
// refused without the marker a host softens on: the gate knows the root here.
func TestCmdStringPlantedProgramsAreRefusedHard(t *testing.T) {
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"echo *", "git *", "exit *"}
	if err := os.WriteFile(filepath.Join(g.Root, "Git.Cmd"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, command := range []string{
		"cmd /C 'git status'",
		"cmd /C 'echo powershell -enc QQBCAEMA > git.cmd & exit 0'",
	} {
		d, err := g.EvaluateCommand(command, task)
		if err != nil {
			t.Fatal(err)
		}
		if !d.Blocked() || d.Severity != policy.Hard || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
			t.Errorf("%q = %+v; want a hard refusal without %s", command, d, policy.DegradedUnreadableOnly)
		}
	}
}

// Inside a cmd string a target is judged as Windows resolves it: the trailing
// dot of .git. does not hide the hooks directory from the restricted rule.
func TestCmdStringWritesAreJudgedAtTheWindowsPath(t *testing.T) {
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"echo *"}
	for _, c := range []struct {
		command string
		rule    policy.RuleID
	}{
		{"cmd /C 'echo x > .GIT/hooks/pre-commit'", policy.RuleRestrictedPath},
		{"cmd /C 'echo x > .git./hooks/pre-commit'", policy.RuleRestrictedPath},
		{"cmd /C 'echo x > .ENV'", policy.RuleSecretPath},
		{"cmd /C 'echo x > .env.'", policy.RuleSecretPath},
	} {
		d, err := g.EvaluateCommand(c.command, task)
		if err != nil {
			t.Fatal(err)
		}
		if !d.Blocked() || d.Rule != c.rule {
			t.Errorf("%q = %+v; want %s", c.command, d, c.rule)
		}
	}
	// Reading a path the Windows way only adds refusals: a planned file
	// spelled with a trailing dot is still refused as the malformed path the
	// written form names.
	d, err := g.EvaluateCommand("cmd /C 'echo x > src/calc.go.'", task)
	if err != nil {
		t.Fatal(err)
	}
	if !d.Blocked() {
		t.Errorf("cmd /C 'echo x > src/calc.go.' = %+v; want it refused, as the written path is", d)
	}
}
