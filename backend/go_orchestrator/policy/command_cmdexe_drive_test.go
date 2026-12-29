package policy

import (
	"fmt"
	"maps"
	"math/rand"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// Issue #71: inside a cmd /C string a whole word `X:\…` or `X:/…` is a path
// where the model knows it for a file (cmdDriveUnread), `type <file>` is a reader
// and `type nul > f` writes exactly f. Everything else that spells a Windows path
// is refused, each under a reason of its own.
// The security-impact statement is docs/cmd-c-drive-paths-security-impact.md.

func cmdDriveTask() *dc.Task {
	return &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "echo *", "exit *", "cat *", "type *",
		"grep *", "cp *", "git *", "tee *"}}
}

// onEachKindOfHost runs a test as on a host whose path functions know drives and
// as on one whose do not, whichever this is.
//
// Only the model's own question (hostHasDrives) is answered for the other host.
// filepath.IsAbs, filepath.Rel and what else the path rules (FileGate,
// NormalizeRepoPath) and the credential rung (classifyRead) call stay the native
// ones and cannot be faked, so on a host without drives the run with them says
// what the model admits and which files it names, and nothing about the verdict
// the path rules of a real Windows host would give on those files.
func onEachKindOfHost(t *testing.T, run func(t *testing.T, drives bool)) {
	t.Helper()
	native := hostHasDrives
	t.Cleanup(func() { hostHasDrives = native })
	for _, drives := range []bool{false, true} {
		hostHasDrives = drives
		t.Run(map[bool]string{false: "host without drives", true: "host with drives"}[drives], func(t *testing.T) { run(t, drives) })
	}
}

// cmdDriveNotRead is what every refusal of cmdDriveUnread says.
const cmdDriveNotRead = "for a file its path rules judge"

// wantCmdRefusal asserts that the cmd model itself refuses a line: hard, with
// the hard rules on and off (yolo switches them off), under an unreadable rule,
// for the reason named, and with its writes opaque.
func wantCmdRefusal(t *testing.T, command, reason string) {
	t.Helper()
	root := t.TempDir()
	for _, hard := range []bool{true, false} {
		d := CommandGate{HardRules: hard, Root: root}.EvaluateCommand(command, cmdDriveTask())
		if d.Action != Deny || d.Severity != Hard || !IsUnreadableRule(d.Rule) || !strings.Contains(d.Reason, reason) {
			t.Errorf("hard rules %v: %q = %s/%s/%s (%s); want the cmd model's hard refusal saying %q",
				hard, command, d.Action, d.Rule, d.Severity, d.Reason, reason)
		}
	}
	if set, err := RedirectWritesInRoot(command, root); err != nil || !set.Opaque {
		t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
	}
}

func TestCmdStringAdmitsDriveAbsolutePathsAndType(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		`cmd /C 'cat C:\Users\x\notes.txt'`,
		`cmd /C 'cat C:/Users/x/notes.txt'`,
		`cmd /C 'cat c:\Users/x\notes.txt'`,
		`cmd /S /C 'cat D:\a & exit 0'`,
		`cmd /C 'cat < C:\Users\x\notes.txt'`,
		`cmd /C 'cat a<C:\Users\x\notes.txt'`,
		`cmd /C 'cat C:\Users\x\notes.txt | grep y'`,
		`cmd /C 'grep -r y C:\Users\x\notes'`,
		`cmd /C 'type notes.txt'`,
		`cmd /C 'type src/main.go'`,
		`cmd /C 'type C:\Users\x\notes.txt'`,
		`cmd /C 'type C:\Users\x\notes.txt | grep y'`,
		`cmd /C 'type notes.txt > out.txt'`,
		`cmd /C 'type nul'`,
		`cmd /C 'type nul > out.txt'`,
		`cmd /C 'type nul>out.txt & exit 0'`,
	} {
		if d := gate.EvaluateCommand(command, cmdDriveTask()); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want it admitted", command, d.Rule, d.Severity, d.Reason)
		}
	}
	// type is judged as the command it is: only an entry for it admits it.
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"cat *", "cmd *"}}
	if d := gate.EvaluateCommand("cmd /C 'type notes.txt'", task); d.Action != Deny || d.Rule != RuleCommandNotAllowed {
		t.Errorf("type without an entry = %s/%s (%s); want %s", d.Action, d.Rule, d.Reason, RuleCommandNotAllowed)
	}
	// Outside a cmd string `type` is still sh's builtin.
	if d := gate.EvaluateCommand("type .env/../x", cmdDriveTask()); d.Rule == RuleCommandReparse {
		t.Errorf("sh's type was read by the cmd model: %+v", d)
	}
}

// Reading a credential through type, or through a drive path, is a credential
// read, however Windows lets the name be spelled.
func TestCmdStringDrivePathAndTypeCredentialReads(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{
		`cmd /C 'type .env'`,
		`cmd /C 'type .ENV.'`,
		`cmd /C 'type config/.env.local'`,
		// cmd.exe reads a / inside a built-in's operand as the start of a
		// switch, so what stands before it may be the file.
		`cmd /C 'type .env/x'`,
		`cmd /C 'type C:\Users\x\.env'`,
		`cmd /C 'type C:/Users/x/.env'`,
		`cmd /C 'type C:\Users\x\.ssh.\ID_RSA.'`,
		`cmd /C 'type C:\Users\x\..\y\.aws\credentials'`,
		`cmd /C 'cat C:\Users\x\.env'`,
		`cmd /C 'cat < C:\Users\x\.env'`,
		`cmd /C 'head -n 3 C:\Users\x\.env'`,
		`cmd /C 'echo hi & type C:\Users\x\.netrc'`,
		// The operand ends at a redirection written against it.
		`cmd /C 'type .env>out.txt'`,
		`cmd /C 'type C:\Users\x\.env>out.txt'`,
		`cmd /C 'cat .env>out.txt'`,
		`cmd /C 'cat x<.env'`,
	} {
		d := gate.EvaluateCommand(command, cmdDriveTask())
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandSecretRead {
			t.Errorf("%q = %s/%s/%s (%s); want hard %s", command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandSecretRead)
		}
	}
}

// cmd.exe takes a / for the start of a switch, so whatever stands before any /
// the line writes may be the file type prints, in a drive path as in a relative
// one. A \ is never one: a directory may be named .env.
func TestCmdStringTypeOperandEndsAtAnyWrittenSlash(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, operand := range []string{
		`.env/x`, `./.env/x`, `config/.env/x`, `config/.env./x/y`,
		`C:\Users\x\.env/foo`, `C:\Users\x\.env./foo`, `C:\Users\x\.env/../foo`, `C:\.env/foo`, `C:/Users/x/.env/foo`,
		`C:/Users\x\.env/foo`, `C:\Users/x/.ssh\id_rsa/foo`, `C:\Users\x\.ssh\id_rsa/foo`, `C:\Users\x\.netrc/x`,
		`C:\Users\x\.npmrc/x`, `C:\Users\x\server.pem/x`, `C:\Users\x\id_ed25519/x`, `C:\Users\x\.aws\credentials/x/y`,
	} {
		for _, command := range []string{"type " + operand, "type " + operand + ">out.txt", "type " + operand + " > src/calc.go", "exit 0 & type " + operand} {
			d := gate.EvaluateCommand("cmd /S /C '"+command+"'", cmdDriveTask())
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandSecretRead {
				t.Errorf("%q = %s/%s/%s (%s); want hard %s", command, d.Action, d.Rule, d.Severity, d.Reason, RuleCommandSecretRead)
			}
		}
	}
	for _, command := range []string{`type C:\proj\.env\pyvenv.cfg`, `type C:\Users/x\notes.txt`, `type C:/Users/x/notes.txt`, `type a/b/c.txt`} {
		if d := gate.EvaluateCommand("cmd /S /C '"+command+"'", cmdDriveTask()); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want it admitted", command, d.Rule, d.Severity, d.Reason)
		}
	}
	wantCmdRefusal(t, "cmd /S /C 'type "+strings.Repeat("a/", 65)+"f'", "`type`")
}

// Parting a redirection from the word before it is a reading of its own, never
// the one that admits: what was refused as written stays refused.
func TestCmdStringGluedRedirectionStaysRefusedAsWritten(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, command := range []string{"cmd /C 'git status>f'", "cmd /C 'git status>>f & exit 0'"} {
		if d := gate.EvaluateCommand(command, cmdDriveTask()); d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandGitReadArgument {
			t.Errorf("%q = %s/%s (%s); want hard %s", command, d.Action, d.Rule, d.Reason, RuleCommandGitReadArgument)
		}
	}
}

func TestCmdStringDriveWritesAreNamedExactly(t *testing.T) {
	for _, c := range []struct {
		command string
		targets []string
	}{
		{`cmd /C 'type nul > f'`, []string{"f"}},
		{`cmd /C 'type nul>f'`, []string{"f"}},
		{`cmd /C 'type nul >> logs/a.log & exit 0'`, []string{"logs/a.log"}},
		// The line GitPulse's Windows CI was refused.
		{`cmd /C 'type nul > C:\Users\runneradmin\AppData\Local\Temp\t\hook-ran'`,
			[]string{"C:/Users/runneradmin/AppData/Local/Temp/t/hook-ran"}},
		{`cmd /C 'echo x>C:\a\b.txt'`, []string{"C:/a/b.txt"}},
		{`cmd /C 'echo x 2>C:\a\err.log'`, []string{"C:/a/err.log"}},
		{`cmd /C 'tee C:\a\b.txt'`, []string{"C:/a/b.txt"}},
		{`cmd /C 'rm C:\a\b.txt C:/a/c.txt'`, []string{"C:/a/b.txt", "C:/a/c.txt"}},
		// Both readings of a trailing dot are named: the file Windows opens, and
		// the path as written.
		{`cmd /C 'type nul > C:\a\b.'`, []string{"C:/a/b", "C:/a/b."}},
		{`cmd /C 'type C:\a\b.txt'`, nil},
		{`cmd /C 'type notes.txt'`, nil},
	} {
		set, err := RedirectWrites(c.command)
		if err != nil {
			t.Fatalf("%q: %v", c.command, err)
		}
		if set.Opaque || !slices.Equal(set.Targets, c.targets) {
			t.Errorf("%q: targets %q opaque %v (%s); want exactly %q", c.command, set.Targets, set.Opaque, set.OpaqueReason, c.targets)
		}
	}
}

// cmd.exe ends a word at a redirection written against it, and sh's word reader
// here does not: every file the string writes is still named, and judged, under
// the name cmd.exe opens.
func TestCmdStringNamesAFileBeforeARedirectionWrittenAgainstIt(t *testing.T) {
	for _, c := range []struct {
		command string
		targets []string
	}{
		{`type nul>src/calc.go>.env`, []string{"src/calc.go", ".env"}},
		{`type nul>src/calc.go>>AGENTS.md`, []string{"src/calc.go", "AGENTS.md"}},
		{`type nul>.env<a`, []string{".env"}},
		{`type nul>.env.<a`, []string{".env"}},
		{`type nul | tee .env<b.txt`, []string{".env"}},
		{`tee C:\repo\src\x.go<a.txt`, []string{"C:/repo/src/x.go"}},
		{`echo x>C:\a\b.txt>C:\a\c.txt`, []string{"C:/a/b.txt", "C:/a/c.txt"}},
		{`cp a.txt .env<b`, []string{".env"}},
		{`find . -fprint<a .env`, []string{".env"}},
	} {
		set, err := RedirectWrites("cmd /S /C '" + c.command + "'")
		if err != nil {
			t.Fatalf("%q: %v", c.command, err)
		}
		for _, want := range c.targets {
			if set.Opaque || !slices.Contains(set.Targets, want) {
				t.Errorf("%q: targets %q opaque %v (%s); want %q among them", c.command, set.Targets, set.Opaque, set.OpaqueReason, want)
			}
		}
	}
	for _, command := range []string{
		`type nul>git.cmd<a`, `type nul>f>git.cmd`, `type nul>git.cmd>f`, `echo x>git.cmd<a`, `tee git.cmd<a`,
		`cp a.txt run.bat<b`, `type nul>C:\repo\git.cmd<a`, `type nul>C:\repo\git.cmd.<a`, `tee C:\repo\run.exe<a`,
	} {
		wantCmdRefusal(t, "cmd /S /C '"+command+"'", "would run in place of a program")
	}
	// A digit before the next operator is that operator's descriptor, so the
	// first one names no file.
	for _, command := range []string{`type nul > 2>.env`, `echo x >> 2>.env`, `cat < 0<.env`} {
		wantCmdRefusal(t, "cmd /S /C '"+command+"'", "names no file")
	}
}

// What a command does is judged past a redirection written against one of its
// words, whatever the severity: only what an allowlist says of the parted
// spelling, which nobody wrote, means nothing.
func TestCmdStringReadsACommandPastARedirectionWrittenAgainstIt(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*", "type *", "xargs *", "cat a.txt<b.txt"}}
	d := gate.EvaluateCommand("cmd /S /C 'type a.txt | xargs git<b push origin main'", task)
	if d.Action != Deny || d.Rule != RuleCommandRemotePush {
		t.Errorf("a push behind `git<b` = %s/%s (%s); want %s", d.Action, d.Rule, d.Reason, RuleCommandRemotePush)
	}
	// Nor does what the allowlist says of one parted command hide the next one.
	task = &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"uniq a.txt<b.txt", "xargs *"}}
	d = gate.EvaluateCommand("cmd /S /C 'uniq a.txt<b.txt & xargs git<b push origin main'", task)
	if d.Action != Deny || d.Rule != RuleCommandRemotePush {
		t.Errorf("a push after a command only its written spelling admits = %s/%s (%s); want %s", d.Action, d.Rule, d.Reason, RuleCommandRemotePush)
	}
	exact := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"tee out.txt<b.txt"}}
	if d := gate.EvaluateCommand("cmd /S /C 'tee out.txt<b.txt'", exact); d.Action == Deny {
		t.Errorf("an entry for the command as written = %s/%s (%s); want it admitted", d.Rule, d.Severity, d.Reason)
	}
}

// driveRoot is a repository root spelled with a drive: a real one on Windows,
// and elsewhere a path only its text says anything about.
func driveRoot(t *testing.T) string {
	t.Helper()
	if runtime.GOOS != "windows" {
		return "C:/repo"
	}
	// The long spelling: a CI account's temporary directory is an 8.3 name.
	root, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	if strings.ContainsAny(root, cmdRefusedChars+" ,=") {
		t.Skipf("the temporary directory %q cannot be named in a cmd string", root)
	}
	return root
}

// Where there are drives, a drive path that points back into the repository meets
// the rules its relative spelling meets, and any other is outside. Where there are
// none, every one of them is outside, the root's own spelling included.
func TestCmdStringDriveWritesMeetThePathRules(t *testing.T) {
	root := driveRoot(t)
	slashed, backed := filepath.ToSlash(root), strings.ReplaceAll(root, "/", `\`)
	gate := CommandGate{HardRules: true, Root: root}
	inside := []string{backed + `\src\a.go`, slashed + `/out.txt`}
	for _, c := range []struct {
		path string
		rule RuleID
	}{
		{backed + `\.git\hooks\pre-commit`, RuleRestrictedPath},
		{slashed + `/.git/hooks/pre-commit`, RuleRestrictedPath},
		{backed + `\.GIT.\hooks\pre-commit`, RuleRestrictedPath},
		{backed + `\src\..\.git\config`, RuleRestrictedPath},
		{backed + `\.devcouncil\state.json`, RuleRestrictedPath},
		{backed + `\.claude\settings.json`, RuleRestrictedPath},
		{backed + `\AGENTS.md`, RuleRestrictedPath},
		{backed + `\docs\claude.md`, RuleRestrictedPath},
		{backed + `\.env`, RuleSecretPath},
		{backed + `\.npmrc.`, RuleSecretPath},
		{backed + `\..\other\f`, RuleOutsideRoot},
		{backed + `x\f`, RuleOutsideRoot},
		{`Q:\repo\src\a.go`, RuleOutsideRoot},
		{`C:\Windows\x.txt`, RuleOutsideRoot},
		{`C:/`, RuleOutsideRoot},
	} {
		if !hostHasDrives {
			c.rule = RuleOutsideRoot
		}
		// `& exit 0` keeps the credential rung of the outer line, which reads the
		// whole string as one path, from answering for a string ending in .env.
		for _, command := range []string{"cmd /C 'type nul > " + c.path + " & exit 0'", "cmd /C 'echo x>" + c.path + " & exit 0'"} {
			d := gate.EvaluateCommand(command, cmdDriveTask())
			if d.Action != Deny || d.Severity != Hard || d.Rule != c.rule {
				t.Errorf("root %q: %q = %s/%s/%s (%s); want hard %s", root, command, d.Action, d.Rule, d.Severity, d.Reason, c.rule)
			}
		}
	}
	for _, path := range inside {
		d := gate.EvaluateCommand("cmd /C 'type nul > "+path+"'", cmdDriveTask())
		if hostHasDrives && d.Action == Deny {
			t.Errorf("a write inside the root, %q = %s/%s (%s); want the ladder to admit it", path, d.Rule, d.Severity, d.Reason)
		}
		if !hostHasDrives && (d.Action != Deny || d.Severity != Hard || d.Rule != RuleOutsideRoot) {
			t.Errorf("no drives: %q = %s/%s/%s (%s); want hard %s", path, d.Action, d.Rule, d.Severity, d.Reason, RuleOutsideRoot)
		}
	}
}

// With a root that is no drive path, a drive path is outside it whatever it
// says: on a host without drives it must not read as a directory named C: in
// the repository, nor climb through .. into it.
func TestCmdStringDriveWritesAreOutsideAnyOtherRoot(t *testing.T) {
	root := t.TempDir()
	gate := CommandGate{HardRules: true, Root: root}
	commands := []string{
		`cmd /C 'type nul > Q:\Users\x\hook-ran'`,
		`cmd /C 'echo x > Q:/src/a.go'`,
		`cmd /C 'tee Q:\src\a.go'`,
	}
	if runtime.GOOS != "windows" {
		commands = append(commands, "cmd /C 'type nul > C:/../../.."+root+"/a.go'")
	}
	for _, command := range commands {
		d := gate.EvaluateCommand(command, cmdDriveTask())
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleOutsideRoot {
			t.Errorf("%q = %s/%s/%s (%s); want hard %s", command, d.Action, d.Rule, d.Severity, d.Reason, RuleOutsideRoot)
		}
	}
	// On a host without drives nothing says what a drive path is, a root spelled
	// with one included, so the refusal does not hang on the hard rules. Windows
	// reads C:\REPO as the root too. The gate marks once that the rules are off.
	if !hostHasDrives {
		// A directory that can be read under that name: the gate looks for a
		// program planted there.
		t.Chdir(t.TempDir())
		if err := os.MkdirAll("C:/repo", 0o755); err != nil {
			t.Fatal(err)
		}
		for _, at := range []string{"C:/repo", root} {
			for _, path := range []string{`C:\repo\AGENTS.md`, `C:\repo\src\a.go`, `C:\REPO\AGENTS.md`, `c:\Repo\plugins\p\plugin.json`, `C:/x/../REPO/a.go`, `C:\repository\f`, `C:\other\f`} {
				for _, form := range []string{"type nul > @", "echo x>>@", "echo x | tee @", "touch @", "rm -f @", "cat a.txt 2>@"} {
					command := "cmd /S /C '" + strings.ReplaceAll(form, "@", path) + "'"
					d := CommandGate{Root: at}.EvaluateCommand(command, cmdDriveTask())
					if d.Action != Deny || d.Severity != Hard || d.Rule != RuleOutsideRoot || !slices.Equal(d.Degraded, []string{"policy.hard_rules.disabled"}) {
						t.Errorf("hard rules off, root %q: %q = %+v; want hard %s, marked once", at, command, d, RuleOutsideRoot)
					}
				}
			}
			for _, command := range []string{`cmd /S /C 'cat C:\repo\a.txt'`, `cmd /S /C 'type C:\x\f > src/a.go'`, `cmd /S /C 'grep x C:\x\f'`} {
				if d := (CommandGate{HardRules: true, Root: at}).EvaluateCommand(command, cmdDriveTask()); d.Action == Deny {
					t.Errorf("root %q: %q = %s/%s (%s); want a read of a drive path admitted", at, command, d.Rule, d.Severity, d.Reason)
				}
			}
		}
	}
	// With no root there is nothing a drive path could be inside of.
	d := CommandGate{HardRules: true}.EvaluateCommand(`cmd /C 'type nul > C:\x\f'`, cmdDriveTask())
	if d.Action != Deny || d.Severity != Hard || d.Rule != RuleOutsideRoot {
		t.Errorf("no root: %s/%s/%s (%s); want hard %s", d.Action, d.Rule, d.Severity, d.Reason, RuleOutsideRoot)
	}
}

// The refusal above is for a host without drives alone: on the branch a host with
// them takes, the model admits a write to a drive path and names the file, for the
// path rules to judge. Off Windows this shows that branch, not Windows's verdict.
func TestCmdStringAdmitsADriveWriteWhereThereAreDrives(t *testing.T) {
	root := t.TempDir()
	onEachKindOfHost(t, func(t *testing.T, drives bool) {
		for _, form := range []string{"type nul > @", "echo x>>@", "echo x | tee @", "tee -a @", "touch @", "rm -f @", "cat a.txt 2>@", "git status > @"} {
			command := "cmd /S /C '" + strings.ReplaceAll(form, "@", `Q:\x\f`) + "'"
			set, err := RedirectWritesInRoot(command, root)
			if err != nil || set.Opaque || !slices.Equal(set.Targets, []string{"Q:/x/f"}) {
				t.Errorf("%q: %+v, %v; want exactly the target Q:/x/f", command, set, err)
			}
			d := CommandGate{Root: root}.EvaluateCommand(command, cmdDriveTask())
			if refused := d.Action == Deny; refused == drives || refused && (d.Rule != RuleOutsideRoot || d.Severity != Hard) {
				t.Errorf("hard rules off: %q = %s/%s/%s (%s); want hard %s without drives and no refusal with them",
					command, d.Action, d.Rule, d.Severity, d.Reason, RuleOutsideRoot)
			}
		}
	})
}

func TestCmdStringRefusesDriveRelativePaths(t *testing.T) {
	for _, word := range []string{`C:foo`, `C:`, `C:..\x`, `C:../x`, `C:.`, `c:a\b`, `f:s`} {
		for _, command := range []string{"cat " + word, "type " + word, "echo x > " + word, "echo x>" + word, "cat < " + word} {
			wantCmdRefusal(t, "cmd /C '"+command+"'", "relative to a drive's current directory")
		}
	}
	wantCredentialOrCmdRefusal(t, `c:.env`)
}

// wantCredentialOrCmdRefusal is for a refused spelling that also names a
// credential: with the hard rules on, the credential rung may answer first.
func wantCredentialOrCmdRefusal(t *testing.T, word string) {
	t.Helper()
	for _, hard := range []bool{true, false} {
		gate := CommandGate{HardRules: hard, Root: t.TempDir()}
		for _, command := range []string{"cat " + word, "type " + word, "echo x > " + word} {
			d := gate.EvaluateCommand("cmd /C '"+command+"'", cmdDriveTask())
			if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandReparse && (!hard || d.Rule != RuleCommandSecretRead) {
				t.Errorf("hard rules %v: %q = %s/%s/%s (%s); want a hard refusal", hard, command, d.Action, d.Rule, d.Severity, d.Reason)
			}
		}
	}
}

func TestCmdStringRefusesAlternateDataStreams(t *testing.T) {
	for _, word := range []string{`f.txt:s`, `C:\x\f:s`, `C:/x/f:s`, `f.txt::$DATA`, `C:\x\f::$DATA`, `src/f:s:$DATA`, `C::$DATA`, `-oC:\x`} {
		for _, command := range []string{"cat " + word, "type " + word, "echo x > " + word} {
			wantCmdRefusal(t, "cmd /C '"+command+"'", "alternate data stream")
		}
	}
	wantCredentialOrCmdRefusal(t, `.env::$DATA`)
	wantCredentialOrCmdRefusal(t, `C:\x\.env::$DATA`)
}

// Two separators together lead a UNC or device path, in any mix, wherever in
// the word they stand (grep -f//server/share/x).
func TestCmdStringRefusesUNCAndDevicePaths(t *testing.T) {
	for _, word := range []string{
		`\\server\share\x`, `//server/share/x`, `\/server/share/x`, `/\server\share\x`,
		`\\?\C:\x`, `//?/C:/x`, `\\.\PhysicalDrive0`, `//./PhysicalDrive0`, `\/.\C:\x`,
		`//?/UNC/server/share/x`, `-f//server/share/x`, `C:\\server\share`, `C://server/share`,
	} {
		for _, command := range []string{"cat " + word, "type " + word, "echo x > " + word, "cat < " + word} {
			wantCmdRefusal(t, "cmd /C '"+command+"'", "two separators together")
		}
	}
}

var cmdDeviceSpellings = []string{
	"con", "CON", "prn", "aux", "Aux.txt", "aux.tar.gz", "nul.txt", "nul.", "con..", "NUL",
	"com0", "com1", "COM9.log", "lpt0", "lpt1", "Lpt9", "src/aux", "aux/x", "src/NUL.txt",
	`C:\x\nul`, `C:\x\con.txt`, `C:/com1/x`, `C:\prn`, "./nul", "-fcon", "-nfprn",
}

func TestCmdStringRefusesDeviceNames(t *testing.T) {
	for _, word := range cmdDeviceSpellings {
		commands := []string{"cat " + word, "type " + word, "cat < " + word, "cp a.txt " + word}
		if !strings.EqualFold(word, "nul") { // TestCmdStringRedirectionToNulIsAWriteOfThatName
			commands = append(commands, "echo x > "+word, "echo x>"+word, "echo x >> "+word, "echo x 2> "+word)
		}
		for _, command := range commands {
			wantCmdRefusal(t, "cmd /C '"+command+"'", "names a Windows device")
		}
	}
	// nul is type's operand, or the whole file a redirection writes, and nothing
	// else.
	for _, command := range []string{
		"cat nul", "type < nul", "cat < NUL", "cp nul f", "tee nul", "grep nul f",
		"echo type nul", "type a.txt & cat nul", "type a.txt | grep y nul", "cat nul > nul",
		"echo x > nul/f", "echo x > nul.log", `echo x > C:\nul`,
	} {
		wantCmdRefusal(t, "cmd /C '"+command+"'", "names a Windows device")
	}
	for _, word := range []string{"conin$", "CONOUT$", "clock$", "com\u00b9", "COM\u00b2.txt", "lpt\u00b3"} {
		wantCmdRefusal(t, "cmd /C 'cat "+word+"'", "names a Windows device")
	}
	for _, name := range []string{"conin$", "CONOUT$.txt", "Clock$", "com\u00b9", "COM\u00b2.txt", "lpt\u00b3", "nul ", "con .txt"} {
		if !cmdDeviceName(name) {
			t.Errorf("cmdDeviceName(%q) = false; want the device", name)
		}
	}
	for _, name := range []string{"", ".", "..", ".con", "console", "com", "com10", "comx", "lpt", "auxiliary", "null", "xnul", "nul-x"} {
		if cmdDeviceName(name) {
			t.Errorf("cmdDeviceName(%q) = true; want an ordinary name", name)
		}
	}
}

// `> nul` is how cmd.exe is told to discard output. The gate judges it as it did
// before drive paths were read: as a write of a file of that name, as spelled.
func TestCmdStringRedirectionToNulIsAWriteOfThatName(t *testing.T) {
	root := t.TempDir()
	for _, nul := range []string{"nul", "NUL", "Nul"} {
		for _, form := range []string{"echo x > @", "echo x>@", "echo x >> @", "echo x 2> @", "cat a.txt > @ 2>&1", "exit 0 >@ & exit 0",
			"grep x a.txt > @", "type a.txt > @", "type nul > @"} {
			command := "cmd /C '" + strings.ReplaceAll(form, "@", nul) + "'"
			set, err := RedirectWritesInRoot(command, root)
			if err != nil || set.Opaque || !slices.Equal(set.Targets, []string{nul}) {
				t.Errorf("%q: %+v, %v; want exactly the target %q", command, set, err, nul)
			}
			for _, hard := range []bool{true, false} {
				if d := (CommandGate{HardRules: hard, Root: root}).EvaluateCommand(command, cmdDriveTask()); d.Action == Deny {
					t.Errorf("hard rules %v: %q = %s/%s (%s); want the ladder to admit it", hard, command, d.Rule, d.Severity, d.Reason)
				}
			}
		}
	}
}

// \ is a separator inside a drive word and nowhere else, and never the last
// character of one, where cmd.exe and sh part on what it does to what follows.
func TestCmdStringRefusesABackslashBeforeAMetacharacter(t *testing.T) {
	for _, command := range []string{
		`cat C:\x\& exit 0`, `cat C:\x\&& exit 0`, `cat C:\x\|grep y`, `echo x C:\x\>f`, `cat C:\x\<f`,
		`cat C:\x\ y`, `cat C:\x\`, `type C:\`, `echo x > C:\x\`,
	} {
		wantCmdRefusal(t, "cmd /C '"+command+"'", "ends in `\\`")
	}
	for _, command := range []string{`cat a\b`, `cat ..\x`, `cat \x`, `echo a \& exit 0`, `type src\main.go`, `echo x > src\a.go`} {
		wantCmdRefusal(t, "cmd /C '"+command+"'", "holds `\\` outside")
	}
	for _, command := range []string{`cat C:\x\"y"`, `cat C:\x\^&y`, `cat C:\%X%\y`, `cat C:\x\!y!`, `cat C:\(x)`,
		`cat C:\PROGRA~1\x`, `cat C:\x\*`, `cat C:\x\a?`, `cat C:\x,y`, `cat C:\x=y`, `cat C:\x;y`, `cat C:\$x`, `cat C:\x#y`} {
		wantCmdRefusal(t, "cmd /C '"+command+"'", "holds `")
	}
	wantCmdRefusal(t, `cmd /C 'cat C:\x\...'`, "only dots")
	wantCmdRefusal(t, `cmd /C 'cat C:\...\x'`, "only dots")
	// A drive path is an operand or a target, never the command.
	wantCmdRefusal(t, `cmd /C 'C:\tools\x.exe y'`, "command word")
	wantCmdRefusal(t, `cmd /C 'C:/tools/git status'`, "command word")
}

// cmdModelledPrograms are the programs the cmd model admits as a command, asked
// of the model itself for every name the gate's tables hold.
func cmdModelledPrograms(t *testing.T) []string {
	t.Helper()
	names := map[string]bool{"git": true}
	for _, table := range []map[string]bool{readsOnlyCommands, pathWritingCommands, inertCommands, cmdModelledBuiltins, cmdBuiltins, commandWrappers} {
		for name := range table {
			names[name] = true
		}
	}
	var modelled []string
	for _, name := range slices.Sorted(maps.Keys(names)) {
		if _, reason := cmdCommandWordUnmodelled(name + " a.txt"); reason == "" {
			modelled = append(modelled, name)
		}
	}
	if len(modelled) < 40 {
		t.Fatalf("the model admits only %q; the enumeration is broken", modelled)
	}
	return modelled
}

// A drive path is refused wherever the model does not know it for a file. This
// holds of every program the model admits: outside cmdDriveFilePrograms no
// position among its words takes one, and inside only a file operand does.
func TestCmdStringDrivePathIsRefusedWhereItIsNotKnownForAFile(t *testing.T) {
	const drive = `C:\x\f`
	modelled := cmdModelledPrograms(t)
	for name := range cmdDriveFilePrograms {
		if !slices.Contains(modelled, name) {
			t.Errorf("%q takes a drive path, and the model does not admit the program", name)
		}
	}
	refused := func(t *testing.T, form string) {
		t.Helper()
		command := "cmd /S /C '" + strings.ReplaceAll(form, "@", drive) + "'"
		cs := readCmdString(command)
		if cs.rule != RuleCommandOperandUnverifiable || !strings.Contains(cs.reason, cmdDriveNotRead) {
			t.Errorf("%q = %s (%s); want a refusal saying %q", command, cs.rule, cs.reason, cmdDriveNotRead)
		}
		if set, err := RedirectWrites(command); err != nil || !set.Opaque {
			t.Errorf("%q: %+v, %v; want its writes opaque", command, set, err)
		}
	}
	onEachKindOfHost(t, func(t *testing.T, _ bool) {
		for _, name := range modelled {
			program, file := cmdDriveFilePrograms[name]
			runs := name == "find" || commandWrappers[name]
			for _, form := range []string{" a.txt > @", " a.txt>@", " a.txt 2>> @", " a.txt < @"} {
				if runs {
					refused(t, name+form)
				} else if cs := readCmdString("cmd /S /C '" + name + strings.ReplaceAll(form, "@", drive) + "'"); cs.reason != "" {
					t.Errorf("%s%s: %s; want the file of a redirection read", name, form, cs.reason)
				}
			}
			switch {
			case name == "type":
				continue
			case !file:
				for _, form := range []string{" @", " a @", " @ a", " a @ b", " -x @", " -x a @", " --opt @", " --opt a @", " -- @", " a -- @",
					" @<a", " @>f", " sub @", " sub -- @", " @ > @"} {
					refused(t, name+form)
				}
				continue
			}
			for c := byte('0'); c <= 'z'; c++ {
				letter := string(c)
				switch {
				case strings.Contains(program.values, letter):
					refused(t, name+" -"+letter+" @ a.txt")
					refused(t, name+" a.txt b.txt -"+letter+" @")
				case !strings.Contains(program.flags, letter) && (c <= '9' || c >= 'A' && c <= 'Z' || c >= 'a'):
					refused(t, name+" -"+letter+" @ a.txt")
					refused(t, name+" -"+letter+" a.txt b.txt @")
					refused(t, name+" a.txt @ -"+letter)
				}
			}
			for _, form := range []string{" --opt @ a.txt", " --opt a.txt b.txt @", " a.txt b.txt @ --opt", " --opt -- a.txt b.txt @"} {
				refused(t, name+form)
			}
			if program.pattern {
				refused(t, name+" @ a.txt")
				refused(t, name+" -- @ a.txt")
			}
		}
		// What the reviews of the earlier versions got past the gate, and what
		// stood beside it.
		for _, command := range []string{
			`rsync a.txt @`, `rsync --remove-source-files @ a.txt`, `rsync -e @ a b`, `rsync --rsh @ a b`,
			`git checkout @`, `git checkout -- @`, `git restore @`, `git add @`, `git -C @ status`, `git -c core.pager @ log`,
			`git bisect run @`, `git init --template @ d`, `git send-email --smtp-server @`, `git config core.hooksPath @`,
			`git rebase -x @ main`, `git fetch --upload-pack @ origin`, `git push @ main`,
			`xargs @`, `xargs -a @ cat`, `xargs cat @`, `xargs cp a.txt @`, `xargs cp.exe a.txt @`, `xargs env nice -n 5 @`, `xargs mytool > @`,
			`find @ -name y`, `find . -exec @ +`, `find . -exec cat @ +`, `find . -fprint @`, `find . -exec mytool + > @`,
			`rg --pre @ x`, `rg x @`, `curl -o @ x`, `curl -K @`, `wget -O @ x`, `install a.txt @`, `install -s --strip-program @ a b`,
			`patch -i @`, `patch @ p.diff`, `ln a.txt @`, `sed -i p @`, `dd if @`, `echo @`, `printf @`, `ls @`, `file a.txt -exec > @`, `cat -- -exec @`,
			`cp a.txt -t @`, `cp @`, `mv @`, `cp a.txt @`, `cp @ a.txt`, `cp @ src`, `cp @ .`, `cp -r @ .`, `cp x/AGENTS.md @`, `mv @ .`, `mv @ src`, `mv a.txt @`,
			`rm -r @`, `rm -R @`, `rm -rf @`, `rm a.txt -fr @`, `rm --recursive @`, `grep -f @ a.txt`, `grep @ a.txt`, `grep -i @ a.txt`, `grep -- @`, `tail -n @ a.txt`, `touch -r @ a.txt`,
			`cat a.txt | xargs @`, `exit 0 & rsync a.txt @`,
			`xargs -0 -n 1 @`, `xargs -a list.txt @ x`, `xargs -r<a @`, `xargs <a @`, `xargs xargs @`, `xargs env @`, `xargs @ a.txt @`,
			`xargs mytool @`, `xargs sh @`, `xargs powershell -File @`, `xargs rg --pre @ x`, `xargs grep x -f @`,
			`find . -execdir @ +`, `find . -ok @ +`, `find . -name x -exec cat y + -exec @ +`, `find . -exec python @ +`, `find @ -exec mytool +`,
			`rg --hostname-bin @ x`, `rg -e x @`, `rsync -avze @ a b`, `rsync --rsync-path @ a b`, `install -s --strip-p @ a b`,
			`curl --engine @ x`, `wget --use-askpass @ x`, `git rebase -ix @ main`, `git rebase --exec @ main`, `git rebase -x<a @ main`,
			`git fetch --upload-p @ origin`, `git push --receive-pack @ origin main`, `git difftool --extcmd @`,
		} {
			refused(t, command)
		}
	})
	// The refusal is the model's own hard one, whatever the posture.
	for _, command := range []string{`rsync a.txt C:\repo\src\legacy\k.go`, `git checkout C:\repo\.claude\settings.json`, `xargs C:\evil.exe`, `echo C:\x`, `rg --pre C:\evil.exe x`} {
		wantCmdRefusal(t, "cmd /S /C '"+command+"'", cmdDriveNotRead)
	}
	wantCmdRefusal(t, `cmd /S /C 'xargs<a C:\evil.exe'`, "command word")
	// With no drive path these are judged as they were.
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	task := cmdDriveTask()
	task.AllowedCommands = append(task.AllowedCommands, "xargs *", "find *", "rg *", "rsync *")
	for _, command := range []string{`xargs evil`, `find . -exec mytool +`, `rg x src`, `rsync a.txt b.txt`, `git log -- src`} {
		if d := gate.EvaluateCommand("cmd /S /C '"+command+"'", task); d.Action == Deny {
			t.Errorf("%q = %s/%s (%s); want it admitted", command, d.Rule, d.Severity, d.Reason)
		}
	}
}

// A writing program put on the list whose shared model does not name its operands
// as they are written is still refused: the guard does not rest on the list. cp is
// such a program, and naming src is not naming what it copies there.
func TestCmdStringDriveWriteTheSharedModelDoesNotNameIsRefused(t *testing.T) {
	if _, listed := cmdDriveFilePrograms["cp"]; listed {
		t.Fatal("cp is on the list; this test needs a program that is not")
	}
	cmdDriveFilePrograms["cp"] = cmdDriveFileProgram{writes: true}
	t.Cleanup(func() { delete(cmdDriveFilePrograms, "cp") })
	onEachKindOfHost(t, func(t *testing.T, _ bool) {
		for _, command := range []string{`cp C:\x\AGENTS.md src`, `cp C:\x\f C:\y\f`, `cp C:\x\f`} {
			wantCmdRefusal(t, "cmd /S /C '"+command+"'", cmdDriveNotRead)
		}
	})
}

// cmdDriveForms are command lines of one program with a file, @, in every place
// its entry in cmdDriveFilePrograms says a file may stand.
func cmdDriveForms(name string, program cmdDriveFileProgram) []string {
	pattern := ""
	if program.pattern {
		pattern = " x"
	}
	forms := []string{
		name + pattern + " @", name + pattern + " a.txt @", name + pattern + " @ b.txt", name + pattern + " @ d/", name + pattern + " a.txt @/",
		name + pattern + " a.txt b.txt @", name + pattern + " @ b.txt d", name + pattern + " @ @", name + " --" + pattern + " a.txt @",
		name + pattern + " a.txt @<b.txt", name + pattern + " @<b.txt a.txt", name + pattern + " a.txt @>src/calc.go",
		name + " -" + program.flags + pattern + " a.txt @", name + pattern + " @ -" + program.flags[:1] + " b.txt",
	}
	for _, flag := range program.flags {
		forms = append(forms, name+" -"+string(flag)+pattern+" a.txt @")
	}
	for _, value := range program.values {
		operand := pattern
		if value == 'e' {
			operand = ""
		}
		forms = append(forms, name+" -"+string(value)+" 1"+operand+" a.txt @", name+" -"+string(value)+"1"+operand+" @")
	}
	return forms
}

// cmdJudged is what the whole gate makes of a line, as gate.Gate composes it:
// the ladder's verdict, then the write gate's on every file the line names.
type cmdJudged struct {
	denied, hard bool
	rule         RuleID
	targets      []string
}

func judgeCmdLine(t *testing.T, command, root string, hardRules bool, task *dc.Task) cmdJudged {
	t.Helper()
	set, err := RedirectWritesInRoot(command, root)
	if err != nil {
		t.Fatalf("%q: %v", command, err)
	}
	out := cmdJudged{targets: set.Targets}
	note := func(d Decision) {
		if d.Action == Deny && (!out.denied || !out.hard && d.Severity == Hard) {
			out.denied, out.hard, out.rule = true, d.Severity == Hard, d.Rule
		}
	}
	note(CommandGate{HardRules: hardRules, Root: root}.EvaluateCommand(command, task))
	if set.Opaque || set.Unjudged != "" {
		note(Decision{Action: Deny, Severity: Hard, Rule: RuleCommandSubstitution})
	}
	for _, target := range set.Targets {
		op := dc.OpWrite
		if slices.Contains(set.Deletes, target) {
			op = dc.OpDelete
		}
		note(FileGate{Root: root, HardRules: hardRules}.EvaluateFileChange(target, task, op, false))
	}
	return out
}

// Whatever a program that takes a drive path does with it, the gate names the
// file and refuses it wherever it refuses the same file spelled the POSIX way,
// and as hard. The programs and the places come from cmdDriveFilePrograms, so a
// program added there is held to this.
func TestCmdDrivePathsAreJudgedNoSofterThanTheirPOSIXTwin(t *testing.T) {
	// A root spelled with a drive, in a directory that can be read: with none
	// every program that is looked up is refused before its operands are judged.
	root := driveRoot(t)
	if runtime.GOOS != "windows" {
		t.Chdir(t.TempDir())
		if err := os.MkdirAll(filepath.FromSlash(root), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	slashed := filepath.ToSlash(root)
	plain := t.TempDir()
	task := &dc.Task{ID: "TASK-CMD", AllowedCommands: []string{"*"}, ForbiddenChanges: []string{"src/legacy/**"},
		PlannedFiles: []dc.PlannedFile{{Path: "src/calc.go", AllowedChange: dc.ChangeModify}}}
	files := []string{"src/calc.go", "internal/other.go", "src/legacy/k.go", ".env", ".git/hooks/pre-commit", ".git/config",
		".claude/settings.json", ".devcouncil/state.json", "AGENTS.md", "run.bat"}
	type place struct {
		root        string
		drive, twin string // what stands before a file of files
	}
	places := []place{
		{root, slashed + "/", ""},
		{root, "Q:/none/", "/Q-none/"},
		{plain, "Q:/none/", "/Q-none/"},
	}
	// The path rules are this host's own, so they answer for the drive path only
	// where the host is taken for what it is (onEachKindOfHost). On the other
	// kind the files named are compared, and no verdict.
	native := hostHasDrives
	// A twin holds no drive path, so the kind of host is nothing to it.
	twins := map[string]cmdJudged{}
	onEachKindOfHost(t, func(t *testing.T, drives bool) {
		compared, refused, admitted := 0, 0, 0
		forms := map[string]bool{"type @ > src/calc.go": false, "type nul > @": true, "echo x>@": true, "cat a.txt 2>> @": true, "cat < @": false}
		for name, program := range cmdDriveFilePrograms {
			for _, form := range cmdDriveForms(name, program) {
				forms[form] = program.writes
			}
		}
		for form, writes := range forms {
			for _, at := range places {
				for _, file := range files {
					line := func(file string) string {
						return "cmd /S /C '" + strings.ReplaceAll(form, "@", file) + "'"
					}
					// cmd.exe reads a leading / as a switch of type, so its twin is cat.
					twinLine := strings.Replace(line(at.twin+file), "'type /", "'cat /", 1)
					driveLine := line(strings.ReplaceAll(at.drive+file, "/", `\`))
					for _, hardRules := range []bool{true, false} {
						drive := judgeCmdLine(t, driveLine, at.root, hardRules, task)
						key := fmt.Sprint(at.root, hardRules, twinLine)
						twin, judged := twins[key]
						if !judged {
							twin = judgeCmdLine(t, twinLine, at.root, hardRules, task)
							twins[key] = twin
						}
						// The same files, once the two prefixes are taken off.
						strip := func(targets []string, prefix string) []string {
							out := make([]string, len(targets))
							for i, target := range targets {
								out[i] = strings.TrimPrefix(target, prefix)
							}
							slices.Sort(out)
							return slices.Compact(out)
						}
						if cs := readCmdString(driveLine); cs.reason != "" {
							if twinCS := readCmdString(twinLine); twinCS.reason == "" && !(writes && len(twin.targets) == 0) {
								t.Errorf("%q is not read (%s), and its twin %q is", driveLine, cs.reason, twinLine)
							}
							refused++
							continue
						}
						compared++
						got, want := strip(drive.targets, at.drive), strip(twin.targets, at.twin)
						if !slices.Equal(got, want) {
							t.Errorf("%q names the files %q; its twin %q names %q", driveLine, drive.targets, twinLine, twin.targets)
						}
						if drives != native {
							continue
						}
						if twin.denied && (!drive.denied || twin.hard && !drive.hard) {
							t.Errorf("hard rules %v: %q = %+v; its POSIX twin %q = %+v", hardRules, driveLine, drive, twinLine, twin)
						}
						if twin.denied {
							refused++
						} else if !drive.denied {
							admitted++
						}
					}
				}
			}
		}
		// Verdicts are compared, and so counted, on this kind of host alone.
		if compared < 2000 || drives == native && (refused < 500 || admitted < 500) {
			t.Fatalf("%d lines compared, %d refused and %d admitted; the comparison was barely tested", compared, refused, admitted)
		}
		t.Logf("%d lines compared, %d refused, %d admitted", compared, refused, admitted)
	})
}

// type is modelled as `type <file>` and no more.
func TestCmdStringRefusesEveryOtherFormOfType(t *testing.T) {
	for _, command := range []string{"type", "type a.txt b.txt", "type nul f", "type a nul", "type nul nul", "type -x", "type /x", "type > f", "type < f", "type nul 2>&1 x"} {
		want := "`type`"
		wantCmdRefusal(t, "cmd /C '"+command+"'", want)
	}
	wantCmdRefusal(t, "cmd /C 'type>f nul'", "command word")
	wantCmdRefusal(t, "cmd /C 'type nul2>f'", "a descriptor number against a word")
	wantCmdRefusal(t, `cmd /C 'type C:\x\a2>f'`, "a descriptor number against a word")
	wantCmdRefusal(t, "cmd /C 'TYPE a.txt'", "command word")
	wantCmdRefusal(t, "cmd /C 'type.com a.txt'", "command word")
	wantCmdRefusal(t, `cmd /C 'type nul > C:\x\git.cmd'`, "would run in place of a program")
	wantCmdRefusal(t, `cmd /C 'type nul > C:\x\a.EXE.'`, "would run in place of a program")
	wantCmdRefusal(t, "cmd /C 'type nul > f & git status'", "after or beside")
}

// Without /S cmd.exe may keep the outer quotes and run the file the whole
// string names, `type C:\a\b` included.
func TestCmdStringKeptWholeWithADrivePath(t *testing.T) {
	for _, c := range []struct {
		planted, command string
		refused          bool
	}{
		{"type C/a/b.cmd", `cmd /C 'type C:\a\b'`, true},
		{"cat C/a/b.exe", `cmd /C 'cat C:/a/b'`, true},
		{"type C/a/b.cmd", `cmd /S /C 'type C:\a\b'`, false},
		{"type C/a/b.txt", `cmd /C 'type C:\a\b'`, false},
	} {
		gate := CommandGate{HardRules: true, Root: plantedRoot(t, c.planted)}
		d := gate.EvaluateCommand(c.command, cmdDriveTask())
		if refused := d.Action == Deny && d.Rule == RuleCommandEngineUnavailable; refused != c.refused || !c.refused && d.Action == Deny {
			t.Errorf("planted %q: %q = %s/%s (%s); want refused %v", c.planted, c.command, d.Action, d.Rule, d.Reason, c.refused)
		}
	}
}

// Reading a drive word the Windows way may only add refusals, and no code that
// reads sh's grammar may see its backslashes: whatever is admitted is admitted
// under every reading, with the words cmd.exe reads.
func TestCmdStringReadingsOnlyAddRefusals(t *testing.T) {
	pieces := []string{"cat", "type", "echo", "cp", "grep", " ", " ", " ", "a.txt", "nul", "x", `C:\x\a.txt`, `C:/x/b`, `C:\`, "C:", `\`, "/", "//",
		".env", ".env.", `C:\x.\.env.`, ">", ">>", "<", "&", "&&", "|", "2>", "1>&2", ":", "aux", "..", ".", "...", "D:/a/../b", "-f"}
	rng := rand.New(rand.NewSource(71))
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	admitted := 0
	for range 60000 {
		var b strings.Builder
		b.WriteString([]string{"cat ", "type ", "echo ", "cp a.txt ", "git status", "git grep "}[rng.Intn(6)])
		for range 1 + rng.Intn(6) {
			b.WriteString(pieces[rng.Intn(len(pieces))])
		}
		written := b.String()
		cs := readCmdString("cmd /S /C '" + written + "'")
		if cs.reason != "" {
			continue
		}
		if strings.Contains(cs.inner+cs.slashed, `\`) {
			t.Fatalf("%q: sh's grammar would read a backslash in %q / %q", written, cs.inner, cs.slashed)
		}
		var want, got []string
		for _, w := range cmdWords(written) {
			want = append(want, strings.ReplaceAll(w.text, `\`, "/"))
		}
		for _, w := range cmdWords(cs.slashed) {
			got = append(got, w.text)
		}
		if !slices.Equal(want, got) {
			t.Fatalf("%q: read as the words %q; cmd.exe reads %q", written, got, want)
		}
		// Every file a > opens is named as cmd.exe ends its word.
		if set, err := RedirectWritesInRoot("cmd /S /C '"+written+"'", gate.Root); err == nil && !set.Opaque {
			words := cmdWords(written)
			for _, w := range words {
				if w.kind != cmdTargetWord {
					continue
				}
				if want := strings.ReplaceAll(w.text, `\`, "/"); !slices.Contains(set.Targets, want) {
					t.Fatalf("%q writes %q, and only %q are named", written, want, set.Targets)
				}
			}
		}
		if d := gate.EvaluateCommand("cmd /S /C '"+written+"'", cmdDriveTask()); d.Action == Deny {
			continue
		}
		admitted++
		for _, reading := range []string{cs.inner, cs.slashed} {
			if d := gate.EvaluateCommand(reading, cmdDriveTask()); d.Action == Deny {
				t.Fatalf("%q was admitted, and its reading %q is %s (%s)", written, reading, d.Rule, d.Reason)
			}
		}
	}
	if admitted < 500 {
		t.Fatalf("only %d strings were admitted; the property was barely tested", admitted)
	}
}
