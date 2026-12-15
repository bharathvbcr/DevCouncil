package gate

import (
	"slices"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// A command inside cmd /C writes files as surely as one on the line itself, so
// the write gate judges them: the policy ladder admits `echo`, and the redirect
// rung is what sees where it writes.
func TestCmdStringWritesFaceTheWriteGate(t *testing.T) {
	g := newGate(t, nil)
	task := testTask()
	task.AllowedCommands = []string{"echo *", "exit *", "cp *", "cat *", "git *"}

	for _, c := range []struct {
		command string
		rule    policy.RuleID
	}{
		{"cmd /C 'echo x > ../outside.txt'", policy.RuleOutsideRoot},
		{"cmd /S /C \"echo x 2> ../err.log & exit 0\"", policy.RuleOutsideRoot},
		{"cmd /C 'echo x > .env'", policy.RuleSecretPath},
		{"cmd /C 'echo x > internal/other.go'", policy.RuleUnplannedScope},
		// A file a command writes through its arguments, as on the line itself.
		{"cmd /C 'cp a.txt internal/other.go'", policy.RuleUnplannedScope},
		{"cmd /C 'echo hi & cp a.txt ../outside.txt'", policy.RuleOutsideRoot},
	} {
		d, err := g.EvaluateCommand(c.command, task)
		if err != nil {
			t.Fatal(err)
		}
		if !d.Blocked() || d.Rule != c.rule {
			t.Errorf("%q = %+v; want it blocked as %s", c.command, d, c.rule)
		}
	}

	// Modelled commands inside cmd /C are admitted when their operands and
	// targets pass policy checks.
	for _, command := range []string{
		"cmd /C 'echo boom 1>&2 & exit 3'",
		"cmd /C 'cat src/calc.go'",
		"cmd /C 'git status'",
		"cmd /C 'cp a.txt src/calc.go'",
	} {
		d, err := g.EvaluateCommand(command, task)
		if err != nil {
			t.Fatal(err)
		}
		if d.Blocked() {
			t.Errorf("%q = %+v; want it allowed", command, d)
		}
	}

	// A command string the gate cannot read is refused without the
	// unreadable-only marker: its writes were never judged, so a host that
	// softens "the gate could not read this" must not run it.
	for _, command := range []string{
		"cmd /C 'echo %X% > .env'",
		"cmd /K 'echo x'",
		// An extension would take cp past the tables that know what it writes.
		"cmd /C 'cp.exe a.txt internal/other.go'",
		// A modelled writer writing a runnable program name is refused hard.
		"cmd /C 'cp a.txt git.cmd'",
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
