package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func review3Task() *dc.Task {
	return &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "echo *", "exit *", "git *", "cp *", "mv *",
		"tar *", "unzip *", "mytool *", "mytool", "npm *", "cat *", "xargs *", "env *", "timeout *", "nice *",
		"find *", "conhost *"}}
}

// N1: a command that may write runs before a later program lookup, and the
// file it writes may be what the lookup finds. Its name is not always one the
// gate can read (cp to a directory, an archive, a checkout, a program the gate
// does not model), so any possible write before a lookup is refused.
func TestCmdStringRefusesAWriteBeforeALookup(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		"cmd /C 'cp sub/git.cmd . & git status'",
		"cmd /C 'mv sub/git.cmd . & git status'",
		"cmd /C 'cp -t . sub/git.cmd & git status'",
		"cmd /C 'cp sub/git.cmd ./ & git status'",
		"cmd /C 'tar -xf a.tar & git status'",
		"cmd /C 'git checkout evil & git status'",
		"cmd /C 'git apply p.patch & git status'",
		"cmd /C 'unzip a.zip & git status'",
		"cmd /C 'mytool & git status'",
		"cmd /C 'echo x > notes.txt & mytool'",
		"cmd /C 'npm install && npm run build'",
	} {
		d := gate.EvaluateCommand(command, review3Task())
		if d.Action != Deny || d.Severity != Hard {
			t.Errorf("%q = %s/%s/%s (%s); want a hard refusal", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
		if set, err := RedirectWrites(command); err != nil || !set.Opaque {
			t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
		}
	}
	for _, command := range []string{
		// The line GitPulse's Windows CI runs: 1>&2 is a descriptor, not a file.
		"cmd /C 'echo boom 1>&2 & exit 3'",
		"cmd /C 'mytool x & echo x > out.txt'",
		"cmd /C 'echo hi & mytool'",
		"cmd /C 'echo x > out.txt & exit 0'",
		"cmd /C 'echo x | mytool'",
	} {
		if d := gate.EvaluateCommand(command, review3Task()); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want it admitted", command, d.Rule, d.Severity, d.Reason)
		}
	}
}

// N2: with no root, a string that looks up no program and keeps no quotes
// needs no directory checked; one that does is refused under a rule outside
// the unreadable class, so no plane attaches the softening marker. A planted
// program is refused under the same rule.
func TestCmdPlantedProgramRefusalIsNotSoftenable(t *testing.T) {
	rootless := CommandGate{HardRules: true}
	if d := rootless.EvaluateCommand("cmd /C 'echo boom 1>&2 & exit 3'", review3Task()); d.Action == Deny {
		t.Errorf("root-less CI line = %s/%s (%s); want it admitted", d.Rule, d.Severity, d.Reason)
	}
	for _, c := range []struct {
		gate    CommandGate
		command string
	}{
		{rootless, "cmd /C 'mytool x'"},
		{rootless, "cmd /C 'exit 0 & mytool'"},
		{CommandGate{HardRules: true, Root: plantedRoot(t, "git.cmd")}, "cmd /C 'git status'"},
		{CommandGate{HardRules: true, Root: plantedRoot(t, "mytool x.exe")}, "cmd /C 'mytool x'"},
	} {
		d := c.gate.EvaluateCommand(c.command, review3Task())
		if d.Action != Deny || d.Severity != Hard || IsUnreadableRule(d.Rule) {
			t.Errorf("root %q: %q = %s/%s/%s (%s); want a hard refusal outside the unreadable class",
				c.gate.Root, c.command, d.Action, d.Rule, d.Severity, d.Reason)
		}
	}
}

// N3: wrappers that take options before cmd, and launchers, still run cmd.
var cmdBehindWrappers = []string{
	"echo x | xargs -0 cmd /C",
	"env -i cmd /C 'echo x > ../o'",
	"timeout 5 cmd /C 'echo hi'",
	"nice -n 5 cmd /C 'echo hi'",
	"find . -execdir cmd /C x ';'",
	"conhost cmd /C 'echo hi'",
	"conhost.exe CMD.EXE /C 'echo hi'",
}

func TestCmdBehindWrapperOptionsIsTheModels(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range cmdBehindWrappers {
		d := gate.EvaluateCommand(command, review3Task())
		if d.Action != Deny || d.Severity != Hard {
			t.Errorf("%q = %s/%s/%s (%s); want a hard refusal", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
		if set, err := RedirectWrites(command); err != nil || !set.Opaque {
			t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
		}
	}
}

// N3 backstop: a refused line that runs cmd in any clause never carries the
// softening marker, whatever refused it. R5 narrowed "names cmd anywhere" to
// command position: cmd as an argument (echo cmd, ls .../CMD.EXE.) keeps the
// marker, below.
func TestUnreadableOnlyIsNeverAddedToALineNamingCmd(t *testing.T) {
	for _, target := range []string{"cd src && cmd /C x", "cd x && conhost cmd.exe", "cd x; C:/Windows/System32/CMD.EXE. /C x"} {
		d := WithUnreadableOnly(Decision{Action: Deny, Rule: RuleCommandDirectoryChange, Severity: Hard, Target: target})
		for _, have := range d.Degraded {
			if have == DegradedUnreadableOnly {
				t.Errorf("%q carries %s", target, DegradedUnreadableOnly)
			}
		}
	}
	for _, target := range []string{"cd src && ls", "cd src && echo cmd", "cd x; ls C:/Windows/System32/CMD.EXE."} {
		d := WithUnreadableOnly(Decision{Action: Deny, Rule: RuleCommandDirectoryChange, Severity: Hard, Target: target})
		if len(d.Degraded) != 1 || d.Degraded[0] != DegradedUnreadableOnly {
			t.Errorf("%q: %v; want the marker", target, d.Degraded)
		}
	}
}

// N4: PATHEXT may name any extension, so any <program>.<ext> in the root is a
// planted program, and so is a write named <program>.<ext>.
func TestCmdPlantedProgramWithAnyExtension(t *testing.T) {
	// Any extension cmd.exe may run by (R2 narrowed "any extension" to these:
	// git.anything is admitted, TestCmdPlantedProgramMatchesOnlyRunnableExtensions).
	for _, planted := range []string{"git.py", "git.pyw", "git.cpl", "GIT.PyW", "git"} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, planted)}
		if d := gate.EvaluateCommand("cmd /C 'git status'", review3Task()); d.Action != Deny || d.Severity != Hard {
			t.Errorf("planted %q: %s/%s (%s); want a hard refusal", planted, d.Rule, d.Severity, d.Reason)
		}
	}
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		"cmd /C 'mytool & echo x > mytool.py'",
		"cmd /C 'mytool & echo x > sub/MYTOOL.cpl'",
	} {
		if d := gate.EvaluateCommand(command, review3Task()); d.Action != Deny || d.Severity != Hard {
			t.Errorf("%q = %s/%s (%s); want a hard refusal", command, d.Rule, d.Severity, d.Reason)
		}
	}
	if d := (CommandGate{HardRules: true, Root: plantedRoot(t, "gitx.py", "notgit.cmd")}).EvaluateCommand("cmd /C 'git status'", review3Task()); d.Action == Deny {
		t.Errorf("unrelated files: %s/%s (%s); want it admitted", d.Rule, d.Severity, d.Reason)
	}
}
