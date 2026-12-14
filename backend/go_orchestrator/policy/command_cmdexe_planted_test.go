package policy

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func plantedRoot(t *testing.T, names ...string) string {
	t.Helper()
	root := t.TempDir()
	for _, name := range names {
		full := filepath.Join(root, filepath.FromSlash(name))
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte("x"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return root
}

// cmd.exe looks in the current directory for <name>.{PATHEXT} before PATH, so
// a command string that writes such a file can run what it wrote.
func TestCmdStringRefusesWritingAProgramItCouldRun(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "echo *", "git *", "cp *", "exit *", "mytool *"}}
	for _, command := range []string{
		"cmd /C 'echo powershell -enc QQBCAEMA > git.cmd & git status'",
		"cmd /C 'echo x > tool.EXE & exit 0'",
		"cmd /C 'echo x > tool.exe. & exit 0'",
		"cmd /C 'cp a.txt run.ps1'",
		"cmd /C 'echo x >> b.Bat'",
		"cmd /C 'echo x > sub/evil.js'",
		"cmd /C 'echo x > a.vbs'",
		"cmd /C 'echo x > a.wsf'",
		"cmd /C 'echo x > a.msc'",
		"cmd /C 'echo x > a.com'",
		"cmd /C 'echo x > mytool & mytool'",
		// Any write before a program lookup (N1), not only one named like a program.
		"cmd /C 'echo x > notes.txt & mytool'",
	} {
		d := gate.EvaluateCommand(command, task)
		if d.Action != Deny || d.Severity != Hard || !IsUnreadableRule(d.Rule) {
			t.Errorf("%q = %s/%s/%s (%s); want a hard refusal", command, d.Action, d.Rule, d.Severity, d.Reason)
		}
		if set, err := RedirectWrites(command); err != nil || !set.Opaque {
			t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
		}
	}
	for _, command := range []string{
		"cmd /C 'echo x > mytool.txt & exit 0'",
		"cmd /C 'echo x > git & exit 0'",
	} {
		if d := gate.EvaluateCommand(command, task); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); it writes no program cmd.exe would run", command, d.Rule, d.Severity, d.Reason)
		}
	}
}

// A program planted in the working directory runs in place of the one the gate
// judged, so a command string whose command word has one there is refused.
func TestCmdStringRefusesAPlantedProgram(t *testing.T) {
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"git *", "mytool *", "echo *", "exit *"}}
	for _, c := range []struct {
		planted []string
		command string
	}{
		{[]string{"git.cmd"}, "cmd /C 'git status'"},
		{[]string{"GIT.BAT"}, "cmd /C 'git status'"},
		{[]string{"git.bat."}, "cmd /C 'echo hi & git status'"},
		{[]string{"Git.Ps1"}, "cmd /S /C 'git status'"},
		{[]string{"mytool.exe"}, "cmd /C 'exit 0 || mytool x'"},
		// Without /S, cmd.exe keeps the outer quotes when the whole string
		// names a program, so a file named after the whole string runs.
		{[]string{"mytool x.exe"}, "cmd /C 'mytool x'"},
		{[]string{"mytool x"}, "cmd /C 'mytool x'"},
	} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, c.planted...)}
		d := gate.EvaluateCommand(c.command, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandEngineUnavailable {
			t.Errorf("planted %q: %q = %s/%s/%s (%s); want hard %s", c.planted, c.command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandEngineUnavailable)
		}
		if set, err := RedirectWritesInRoot(c.command, gate.Root); err != nil || !set.Opaque {
			t.Errorf("planted %q: %q: %+v, %v; want its writes opaque", c.planted, c.command, set, err)
		}
	}
	for _, c := range []struct {
		planted []string
		command string
	}{
		{nil, "cmd /C 'git status'"},
		{[]string{"notgit.txt", "gitx.cmd"}, "cmd /C 'git status'"},
		// /S strips the outer quotes whatever they hold.
		{[]string{"mytool x.exe"}, "cmd /S /C 'mytool x'"},
		// A string with an operator is never kept whole.
		{[]string{"mytool x.exe"}, "cmd /C 'mytool x & exit 0'"},
	} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, c.planted...)}
		if d := gate.EvaluateCommand(c.command, task); d.Action == Deny {
			t.Errorf("planted %q: %q = %s/%s (%s); want it admitted", c.planted, c.command, d.Rule, d.Severity, d.Reason)
		}
	}
	// With no root there is no directory to check, so the string is refused.
	d := CommandGate{HardRules: true}.EvaluateCommand("cmd /C 'git status'", task)
	if d.Action != Deny || d.Severity != Hard {
		t.Errorf("no root: %s/%s (%s); want a hard refusal", d.Rule, d.Severity, d.Reason)
	}
}

// Without /S, cmd.exe keeps the outer quotes when the whole string holds a
// space and no operator, including a slash-separated path under the working
// directory (e.g. `echo sub/payload` running `echo sub/payload.cmd`).
func TestCmdStringRefusesPlantedSubdirectoryProgram(t *testing.T) {
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"echo *", "mytool *"}}
	for _, c := range []struct {
		planted []string
		command string
	}{
		{[]string{"echo sub/payload.cmd"}, "cmd /C 'echo sub/payload'"},
		{[]string{"echo sub/payload.cmd"}, "cmd /C 'echo sub/payload.cmd'"},
		{[]string{"Echo Sub/Payload.CMD"}, "cmd /C 'echo sub/payload'"},
		{[]string{"Echo Sub/Payload.CMD"}, "cmd /C 'echo Sub./Payload'"},
		{[]string{"echo sub/deep/payload.bat"}, "cmd /C 'echo sub/deep/payload'"},
		// .. segments escape root and cannot be verified.
		{nil, "cmd /C 'echo sub/../payload'"},
		{nil, "cmd /C 'echo a/../../b'"},
	} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, c.planted...)}
		for _, tc := range []*dc.Task{task, nil} {
			d := gate.EvaluateCommand(c.command, tc)
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandEngineUnavailable {
				t.Errorf("planted %q (task=%v): %q = %s/%s/%s (%s); want hard %s",
					c.planted, tc != nil, c.command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandEngineUnavailable)
			}
		}
		if set, err := RedirectWritesInRoot(c.command, gate.Root); err != nil || !set.Opaque {
			t.Errorf("planted %q: %q: %+v, %v; want its writes opaque", c.planted, c.command, set, err)
		}
	}

	// A symlink directory escaping root must be refused.
	outside := t.TempDir()
	if err := os.WriteFile(filepath.Join(outside, "payload.cmd"), []byte("x"), 0o644); err != nil {
		t.Fatal(err)
	}
	symRoot := t.TempDir()
	if err := os.Symlink(outside, filepath.Join(symRoot, "echo sub")); err != nil {
		t.Skipf("symlink unsupported: %v", err)
	}
	symGate := CommandGate{HardRules: true, Root: symRoot}
	if d := symGate.EvaluateCommand("cmd /C 'echo sub/payload'", task); d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandEngineUnavailable {
		t.Errorf("symlink escape = %s/%s/%s (%s); want hard %s", d.Action, d.Rule, d.Severity, d.Reason, RuleCommandEngineUnavailable)
	}

	// Benign cases remain admitted: no matching dir, /S strips quotes, or non-runnable extension.
	for _, c := range []struct {
		planted []string
		command string
	}{
		{nil, "cmd /C 'echo a/b'"},
		{[]string{"echo sub/payload.cmd"}, "cmd /S /C 'echo sub/payload'"},
		{[]string{"echo sub/payload.txt"}, "cmd /C 'echo sub/payload'"},
		{[]string{"echo sub/other.cmd"}, "cmd /C 'echo sub/payload'"},
	} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, c.planted...)}
		if d := gate.EvaluateCommand(c.command, task); d.Action == Deny {
			t.Errorf("planted %q: %q = %s/%s (%s); want it admitted", c.planted, c.command, d.Rule, d.Severity, d.Reason)
		}
	}
}

// Windows resolves a path without regard to case and drops the trailing dots
// and spaces of each segment, so inside a cmd string the gate reads operands
// and redirect targets that way before any path rule runs. The path matchers
// already fold case; these pin it for cmd strings.
func TestCmdStringPathsAreReadTheWindowsWay(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "cat *", "mytool *", "echo *"}}
	for _, c := range []struct {
		command string
		rule    RuleID
	}{
		{"cmd /C 'cat .ENV'", RuleCommandSecretRead},
		{"cmd /C 'cat .env.'", RuleCommandSecretRead},
		{"cmd /C 'mytool .GIT/config'", RuleCommandOperandUnverifiable},
		{"cmd /C 'mytool .git./config'", RuleCommandOperandUnverifiable},
		{"cmd /C 'mytool .git../config'", RuleCommandOperandUnverifiable},
		{"cmd /C 'mytool ...'", RuleCommandReparse},
		{"cmd /C 'mytool a/..../b'", RuleCommandReparse},
	} {
		d := gate.EvaluateCommand(c.command, task)
		if d.Action != Deny || d.Rule != c.rule {
			t.Errorf("%q = %s/%s (%s); want %s", c.command, d.Action, d.Rule, d.Reason, c.rule)
		}
	}
	for _, c := range []struct {
		command string
		target  string
	}{
		{"cmd /C 'echo x > .git./hooks/pre-commit'", ".git/hooks/pre-commit"},
		{"cmd /C 'echo x > .env.'", ".env"},
		{"cmd /C 'echo x > src./a.go..'", "src/a.go"},
		{"cmd /C 'echo x > ../out'", "../out"},
	} {
		set, err := RedirectWrites(c.command)
		if err != nil || set.Opaque || len(set.Targets) == 0 || set.Targets[0] != c.target {
			t.Errorf("%q: %+v, %v; want the target %q judged first", c.command, set, err, c.target)
		}
	}
}
