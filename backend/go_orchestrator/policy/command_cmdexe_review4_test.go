package policy

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func review4Task() *dc.Task {
	return &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "go *", "cargo *", "bun *", "uv *", "yarn",
		"pytest", "git *", "mytool *", "mytool", "cat *", "grep *", "findstr *", "echo *", "exit *"}}
}

// runsCmdAnywhere reports whether the cmd model claims any clause of a line.
func runsCmdAnywhere(line string) bool {
	for _, clause := range SplitCommandChain(line) {
		if readCmdString(clause).runs {
			return true
		}
	}
	return false
}

// R2: only a runnable extension makes a file in the root a planted program; a
// project manifest named after the tool is not one.
func TestCmdPlantedProgramMatchesOnlyRunnableExtensions(t *testing.T) {
	for _, c := range []struct{ manifest, command string }{
		{"go.mod", "cmd /C 'go build ./...'"},
		{"Cargo.toml", "cmd /C 'cargo build'"},
		{"bun.lockb", "cmd /C 'bun install'"},
		{"uv.lock", "cmd /C 'uv sync'"},
		{"yarn.lock", "cmd /C 'yarn'"},
		{"pytest.ini", "cmd /C 'pytest'"},
		{"git.anything", "cmd /C 'git status'"},
	} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, c.manifest)}
		if d := gate.EvaluateCommand(c.command, review4Task()); d.Action == Deny {
			t.Errorf("with %s: %q = %s/%s (%s); want it admitted", c.manifest, c.command, d.Rule, d.Severity, d.Reason)
		}
	}
	for _, planted := range []string{"git.py", "git.pyw", "GIT.PyW", "git.cpl", "git.ps1", "git.CMD", "git"} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, planted)}
		if d := gate.EvaluateCommand("cmd /C 'git status'", review4Task()); d.Rule != RuleCommandEngineUnavailable {
			t.Errorf("planted %q: %s/%s (%s); want %s", planted, d.Rule, d.Severity, d.Reason, RuleCommandEngineUnavailable)
		}
	}
	// The gate process's own PATHEXT adds to the set.
	t.Setenv("PATHEXT", ".COM;.EXE;.Foo")
	gate := CommandGate{HardRules: true, Root: plantedRoot(t, "git.foo")}
	if d := gate.EvaluateCommand("cmd /C 'git status'", review4Task()); d.Rule != RuleCommandEngineUnavailable {
		t.Errorf("PATHEXT .Foo, planted git.foo: %s/%s (%s); want %s", d.Rule, d.Severity, d.Reason, RuleCommandEngineUnavailable)
	}
	// A write named after a program with no runnable extension is not one.
	plain := CommandGate{HardRules: true, Root: t.TempDir()}
	if d := plain.EvaluateCommand("cmd /C 'mytool & echo x > mytool.toml'", review4Task()); d.Action == Deny {
		t.Errorf("mytool.toml: %s/%s (%s); want it admitted", d.Rule, d.Severity, d.Reason)
	}
}

// R1: the commands of a pipeline run at once, so a writer on any side of it
// comes before every lookup in it.
func TestCmdStringPipelineWriterPrecedesEveryLookupInIt(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		"cmd /C 'cat a.txt | mytool'",
		"cmd /C 'mytool | cat'",
		"cmd /C 'echo hi & cat a.txt | mytool x'",
	} {
		d := gate.EvaluateCommand(command, review4Task())
		if d.Action != Deny || d.Severity != Hard {
			t.Errorf("%q = %s/%s/%s (%s); want a hard refusal", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
	}
	for _, command := range []string{
		"cmd /C 'echo x | findstr x'",
		"cmd /C 'cat a.txt | grep x'",
		"cmd /C 'mytool'",
	} {
		if d := gate.EvaluateCommand(command, review4Task()); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want it admitted", command, d.Rule, d.Severity, d.Reason)
		}
	}
}

// R3: after a wrapper only the program it runs is checked for cmd, past the
// wrapper's options and their values; its arguments are not.
func TestCmdAfterAWrapperIsOnlyTheProgramItRuns(t *testing.T) {
	for _, line := range []string{
		"xargs grep -n cmd",
		"echo x | xargs -n 1 grep cmd",
		"timeout 60 rg cmd src",
		"env FOO=1 grep cmd.exe log.txt",
		"nice make cmd",
		"find . -exec grep -l cmd {} +",
		"find . -name cmd.exe",
	} {
		if runsCmdAnywhere(line) {
			t.Errorf("%q was read as a run of cmd", line)
		}
		if set, err := RedirectWrites(line); err != nil || set.Opaque {
			t.Errorf("%q: %+v, %v; want it not opaque", line, set, err)
		}
	}
	for _, line := range append(append([]string{}, cmdBehindWrappers...),
		"printf x | gsudo cmd",
		"echo x | xargs -n 1 cmd /C",
		"echo x | xargs -I {} cmd /C {}",
		"nice -n 5 xargs -0 cmd /C",
		"sudo -u x cmd /C 'echo hi'",
	) {
		if !runsCmdAnywhere(line) {
			t.Errorf("%q was not read as a run of cmd", line)
		}
	}
}

// Audit: a POSIX shell builtin is a program cmd.exe looks up on PATH, so the
// gate's inert reading of it does not hold inside a cmd string.
func TestCmdStringRefusesShellOnlyBuiltins(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		"cmd /C 'export ../x'",
		"cmd /C 'true'",
		"cmd /C 'test -f x'",
		"cmd /C 'read x'",
		"cmd /C 'alias x'",
	} {
		d := gate.EvaluateCommand(command, review4Task())
		if d.Action != Deny || d.Severity != Hard || !strings.Contains(d.Reason, "cmd") {
			t.Errorf("%q = %s/%s/%s (%s); want a hard refusal", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
	}
}
