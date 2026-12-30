package gate

import (
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

var cmdDrivePostures = []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo}

// Every spelling issue #71 keeps refused is refused hard in every posture,
// without the marker a host softens on. The rows with no drive path that were
// refused before it (globs, a comma, =, type, the other built-ins) pin that.
func TestCmdPathSpellingsStayRefusedInEveryPosture(t *testing.T) {
	// Each group is refused by the guard written for it, not by a broader one.
	guards := map[string]string{
		"drive-relative": "relative to a drive's current directory", "data stream": "alternate data stream",
		"unc or device": "two separators together", "device name": "names a Windows device",
		"backslash": "ends in `\\`", "backslash outside a drive path": "holds `\\` outside", "short name": "holds `~`",
		"percent": "holds `%`", "caret": "holds `^`", "bang": "holds `!`", "quote": "holds `\"`",
		"star": "holds `*`", "question mark": "holds `?`", "bracket": "holds `[`", "brace": "holds `{`", "comma": "holds `,`", "equals": "holds `=`",
		"drive path as the program": "command word", "three dots in a drive path": "only dots", "type": "`type` is", "another built-in": "is a cmd.exe built-in",
		"drive path not known for a file": "for a file its path rules judge",
	}
	groups := map[string][]string{
		"drive-relative":            {`cat C:foo`, `cat C:`, `type C:..\x`, `echo x > C:foo`, `type nul > C:foo`, `type f:s`},
		"data stream":               {`type f.txt:s`, `cat C:\x\f:s`, `type f.txt::$DATA`, `echo x > src/calc.go:s`, `type nul > C:\x\f:s`, `cat -oC:\x`},
		"drive path as the program": {`C:\tools\x.exe y`, `C:/tools/git status`},
		"unc or device": {`cat \\server\share\x`, `cat //server/share/x`, `cat \/server/x`, `cat /\server/x`, `type \\?\C:\x`,
			`type \\.\C:`, `cat //./PhysicalDrive0`, `cat //?/C:/x`, `echo x > //server/share/x`, `grep -f//server/share/p x`},
		"device name": {`cat aux`, `cat CON`, `type prn`, `cat src/Nul.txt`, `type C:\x\nul`, `cat nul`, `echo x > prn`, `echo x > nul.txt`,
			`cat < nul`, `type NUL`, `cat com1`, `cat COM0.txt`, `cat lpt9.`, `cat conin$`, `cat conout$`, `cat clock$`, "cat com\u00b9", "cat LPT\u00b3.txt"},
		"backslash":                      {`cat C:\x\& exit 0`, `cat C:\x\|grep y`, `echo x C:\x\>f`, `cat C:\x\`},
		"backslash outside a drive path": {`cat a\b`, `type nul > a\b`},
		"short name":                     {`cat C:\PROGRA~1\x`},
		"percent":                        {`cat C:\%X%\y`},
		"caret":                          {`cat C:\x^y`, `cat C:\x\^&y`},
		"bang":                           {`cat C:\!x!`},
		"quote":                          {`cat C:\x\"y"`},
		"star":                           {`cat C:\x\*`, `cat a*`, `type *.txt`},
		"question mark":                  {`cat C:\x\a?`, `cat a?`},
		"bracket":                        {`cat C:\x\[ab]`, `cat [ab]`},
		"brace":                          {`cat C:\x\{a}`, `cat {a}`},
		"comma":                          {`cat C:\x,y`, `cat x,y`, `type x,y`},
		"equals":                         {`cat C:\x=y`, `cat x=y`, `type x=y`},
		"three dots in a drive path":     {`cat C:\x\...`, `type C:\...\x`, `echo x > C:\x\....`},
		"type":                           {`type`, `type a.txt b.txt`, `type nul f`, `type -x`, `type /x`, `type > f`},
		"another built-in":               {`copy a b`, `copy a C:\x\f`, `move a b`, `del C:\x\f`, `mkdir C:\x\d`, `ren a b`, `dir C:\x`, `cd C:\x`, `mklink a C:\x`, `start C:\x\f`},
		"drive path not known for a file": {`rsync a.txt C:\repo\src\legacy\k.go`, `rsync --remove-source-files C:\repo\internal\other.go a.txt`,
			`git checkout C:\repo\.claude\settings.json`, `git init --template C:\evil d`, `git bisect run C:\evil.exe`, `git send-email --smtp-server C:\evil.exe`,
			`xargs C:\evil.exe`, `xargs cat C:\x\f`, `find . -exec C:\evil\run +`, `find C:\x -delete`, `rg --pre C:\evil.exe x`, `curl -K C:\x.cfg`,
			`patch -i C:\p.diff`, `install a.txt C:\x\f`, `cp -t C:\x a.txt`, `cp --target-dir d C:\x\f`, `grep -f C:\x\f a.txt`, `grep C:\x a.txt`, `echo C:\x`,
			`cat --opt C:\x\f`, `tail -x C:\x\f`, `wget -O C:\x\f x`, `ln a.txt C:\x\f`, `sed -i p C:\x\f`, `dd C:\x\f`, `jq x C:\x\f`, `ls C:\x`, `diff a C:\x\f`,
			// A copy or a move into a directory, and a removal of a tree, reach files
			// the line does not name.
			`cp C:\x\AGENTS.md src`, `cp C:\x\AGENTS.md src/`, `cp C:\x\run.bat src`, `cp C:\x\git.exe .`, `cp C:\x\AGENTS.md src/..`, `cp -r C:\x .`,
			`cp a.txt C:\x\f`, `cp x/AGENTS.md C:\repo`, `mv C:\x .`, `mv C:\x src`, `mv C:\x\AGENTS.md .`, `mv a.txt C:\x\f`,
			`rm -r C:\x`, `rm -rf C:\x`, `rm -R C:\x`},
	}
	for name, commands := range groups {
		t.Run(name, func(t *testing.T) {
			for _, posture := range cmdDrivePostures {
				g := newGate(t, map[string]string{flags.HarnessPosture: posture})
				task := testTask()
				task.AllowedCommands = []string{"*", "echo *", "cat *", "type *", "grep *", "exit *"}
				for _, inner := range commands {
					command := "cmd /C '" + inner + "'"
					d, err := g.EvaluateCommand(command, task)
					if err != nil {
						t.Fatal(err)
					}
					if !d.Blocked() || d.Severity != policy.Hard || !policy.IsUnreadableRule(d.Rule) ||
						!strings.Contains(d.Reason, guards[name]) || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
						t.Errorf("posture %s: %q = %+v; want the cmd model's hard refusal saying %q, without %s",
							posture, command, d, guards[name], policy.DegradedUnreadableOnly)
					}
				}
			}
		})
	}
}

func TestCmdDriveReadsAndTypeAreAdmittedInEveryPosture(t *testing.T) {
	for _, posture := range cmdDrivePostures {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"cat *", "type *", "exit *"}
		for _, command := range []string{
			`cmd /C 'cat C:\Users\x\notes.txt'`,
			`cmd /C 'type C:/Users/x/notes.txt'`,
			`cmd /C 'type src/calc.go'`,
			`cmd /C 'type nul > src/calc.go'`,
			`cmd /C 'type nul>src/calc.go & exit 0'`,
		} {
			d, err := g.EvaluateCommand(command, task)
			if err != nil {
				t.Fatal(err)
			}
			if d.Blocked() {
				t.Errorf("posture %s: %q = %+v; want it allowed", posture, command, d)
			}
		}
	}
}

// What a drive path names is judged by the rules its POSIX twin meets, in each
// posture: the same rule refuses both, or neither is refused. A write is the
// exception on a host without drives (TestCmdWriteToADrivePathOnAHostWithoutDrives).
func TestCmdDrivePathsMeetTheRulesOfAnAbsolutePath(t *testing.T) {
	for _, posture := range cmdDrivePostures {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"cat *", "type *", "echo *", "tee *"}
		for _, c := range []struct {
			drive, twin string
			rule        policy.RuleID
		}{
			{`cmd /C 'type nul > Q:\Users\x\hook-ran'`, "echo x > /Users-none/x/hook-ran", policy.RuleOutsideRoot},
			{`cmd /C 'echo x > Q:/Users/x/f'`, "echo x > /Users-none/x/f", policy.RuleOutsideRoot},
			{`cmd /C 'tee Q:\Users\x\f'`, "tee /Users-none/x/f", policy.RuleOutsideRoot},
			{`cmd /C 'type Q:\Users\x\.env'`, "cat /Users-none/x/.env", policy.RuleCommandSecretRead},
			{`cmd /C 'type .env'`, "cat .env", policy.RuleCommandSecretRead},
		} {
			drive, err := g.EvaluateCommand(c.drive, task)
			if err != nil {
				t.Fatal(err)
			}
			twin, err := g.EvaluateCommand(c.twin, task)
			if err != nil {
				t.Fatal(err)
			}
			// Where there are no drives a write to one is refused in yolo too.
			unplaced := c.rule == policy.RuleOutsideRoot && runtime.GOOS != "windows"
			if !unplaced && (drive.Blocked() != twin.Blocked() || drive.Blocked() && drive.Rule != twin.Rule) {
				t.Errorf("posture %s: %q = %+v; its POSIX twin %q = %+v", posture, c.drive, drive, c.twin, twin)
			}
			if (posture != flags.PostureYolo || unplaced) && (!drive.Blocked() || drive.Severity != policy.Hard || drive.Rule != c.rule) {
				t.Errorf("posture %s: %q = %+v; want hard %s", posture, c.drive, drive, c.rule)
			}
		}
		// A write named by type meets the task's scope as any other does.
		d, err := g.EvaluateCommand("cmd /C 'type nul > internal/other.go'", task)
		if err != nil {
			t.Fatal(err)
		}
		if posture == flags.PostureStrict && (!d.Blocked() || d.Rule != policy.RuleUnplannedScope) {
			t.Errorf("posture %s: unplanned write = %+v; want %s", posture, d, policy.RuleUnplannedScope)
		}
		// .env is no agent's to write through type either.
		d, err = g.EvaluateCommand("cmd /C 'type nul > .env'", task)
		if err != nil {
			t.Fatal(err)
		}
		if posture != flags.PostureYolo && (!d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleSecretPath) {
			t.Errorf("posture %s: type nul > .env = %+v; want hard %s", posture, d, policy.RuleSecretPath)
		}
	}
}

// `> nul` is judged as it was before drive paths were read: a write of a file of
// that name, which a task's scope refuses softly and nothing else does. Windows says
// that the name is a device and no file in the repository, so there it is refused hard.
func TestCmdRedirectionToNulIsJudgedAsAFileOfThatName(t *testing.T) {
	for _, posture := range cmdDrivePostures {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*", "echo *", "cat *", "type *", "exit *"}
		for _, command := range []string{`cmd /C 'echo x > nul'`, `cmd /C 'echo x>NUL'`, `cmd /C 'cat a.txt > nul 2>&1'`, `cmd /C 'echo x 2>> Nul'`,
			`cmd /C 'type a.txt > nul'`, `cmd /C 'type nul > nul'`} {
			d, err := g.EvaluateCommand(command, task)
			if err != nil {
				t.Fatal(err)
			}
			if runtime.GOOS == "windows" {
				hard := posture != flags.PostureYolo
				if d.Blocked() != hard || hard && (d.Severity != policy.Hard || d.Rule != policy.RuleOutsideRoot) {
					t.Errorf("posture %s: %q = %+v; want hard %s, and in yolo no refusal", posture, command, d, policy.RuleOutsideRoot)
				}
				continue
			}
			if strict := posture == flags.PostureStrict; d.Blocked() != strict || strict && (d.Severity == policy.Hard || d.Rule != policy.RuleUnplannedScope) {
				t.Errorf("posture %s: %q = %+v; want a soft %s in strict and no refusal elsewhere", posture, command, d, policy.RuleUnplannedScope)
			}
		}
	}
}

// cmdDriveWriteForms are the ways a modelled command writes or removes a file, @,
// that a drive path may name.
var cmdDriveWriteForms = []string{"rm @", "touch @", "echo x | tee @", "echo x > @", "echo x>>@", "type nul > @", "tee @<a.txt", "cat a.txt 2> @", "git status > @"}

// A host without drives cannot tell what a drive path is: not that C:/repo/x is
// in a root spelled C:/repo, and not that C:/repo is the directory it knows as
// /mnt/c/repo. The organisation's forbidden files, and the task's, would go
// unasked. So a write to one is refused hard in every posture, yolo included.
func TestCmdWriteToADrivePathOnAHostWithoutDrives(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("this host has drives: TestCmdDrivePathIntoADriveRootMeetsItsTwinsRule")
	}
	t.Chdir(t.TempDir())
	if err := os.MkdirAll("C:/repo", 0o755); err != nil {
		t.Fatal(err)
	}
	for _, root := range []string{"C:/repo", t.TempDir()} {
		for _, posture := range cmdDrivePostures {
			g := newGateAtRoot(t, root, map[string]string{flags.HarnessPosture: posture})
			g.SetOrgPolicy(policy.OrgPolicy{ForbiddenChanges: []string{"org/**"}})
			task := testTask()
			task.AllowedCommands = []string{"*"}
			for _, form := range cmdDriveWriteForms {
				for _, file := range []string{`C:\repo\org\x.go`, `C:\repo\src\legacy\k.go`, `C:\repo\docs\notes.md`, `C:\repo\src\calc.go`, `C:/repo/src/calc.go`,
					`c:\REPO\org\x.go`, `C:\x\..\repo\org\x.go`, `C:\repo\AGENTS.md`, `C:\x\f`} {
					command := "cmd /S /C '" + strings.ReplaceAll(form, "@", file) + "'"
					d, err := g.EvaluateCommand(command, task)
					if err != nil {
						t.Fatal(err)
					}
					if !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleOutsideRoot || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
						t.Errorf("root %s, posture %s: %q = %+v; want hard %s, without %s", root, posture, command, d, policy.RuleOutsideRoot, policy.DegradedUnreadableOnly)
					}
				}
			}
		}
	}
}

// With the repository on a drive this host has, a file in it named by its drive
// path meets the rule its relative spelling meets, through the whole gate and
// whichever modelled form writes it: the organisation's forbidden files, the
// task's, its read-only ones and its scope.
// (policy.TestCmdDrivePathsAreJudgedNoSofterThanTheirPOSIXTwin holds every
// program that takes a drive path to its POSIX twin.)
func TestCmdDrivePathIntoADriveRootMeetsItsTwinsRule(t *testing.T) {
	if runtime.GOOS != "windows" {
		t.Skip("this host has no drives: TestCmdWriteToADrivePathOnAHostWithoutDrives")
	}
	long, err := filepath.EvalSymlinks(t.TempDir())
	if err != nil {
		t.Fatal(err)
	}
	root := filepath.ToSlash(long)
	if strings.ContainsAny(root, "~ ,=%!^&()'$`;#*?[]{}@") {
		t.Skipf("the temporary directory %q cannot be named in a cmd string", root)
	}
	for _, posture := range cmdDrivePostures {
		g := newGateAtRoot(t, root, map[string]string{flags.HarnessPosture: posture})
		g.SetOrgPolicy(policy.OrgPolicy{ForbiddenChanges: []string{"org/**"}})
		task := testTask()
		task.AllowedCommands = []string{"*"}
		for _, form := range cmdDriveWriteForms {
			for _, file := range []string{"org/x.go", "src/legacy/k.go", "docs/notes.md", "src/calc.go", "internal/other.go", ".claude/settings.json", "AGENTS.md", "run.bat"} {
				command := "cmd /S /C '" + strings.ReplaceAll(form, "@", strings.ReplaceAll(root+"/"+file, "/", `\`)) + "'"
				d, err := g.EvaluateCommand(command, task)
				if err != nil {
					t.Fatal(err)
				}
				twin, err := g.EvaluateCommand("cmd /S /C '"+strings.ReplaceAll(form, "@", file)+"'", task)
				if err != nil {
					t.Fatal(err)
				}
				// The gate takes the `<` for part of the name, which Windows allows in none. By
				// its drive path the file is first known for a prompt input.
				named := d.Rule == twin.Rule || strings.Contains(form, "@<") && file == "AGENTS.md" &&
					d.Rule == policy.RuleRestrictedPath && twin.Rule == policy.RuleOutsideRoot
				if d.Blocked() != twin.Blocked() || twin.Blocked() && (!named || d.Severity != twin.Severity) {
					t.Errorf("posture %s: %q = %+v; its relative twin = %+v", posture, command, d, twin)
				}
			}
		}
	}
}

// A redirection written against a file's name, a / written after it, and a
// drive path run as a program are the spellings an independent review got past
// the gate: each is refused in every posture as its plain spelling is.
func TestCmdGluedAndCutSpellingsAreJudgedAsTheirPlainOnes(t *testing.T) {
	for _, posture := range cmdDrivePostures {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*", "cat *", "type *", "echo *", "cp *", "tee *", "xargs *", "find *"}
		task.ForbiddenChanges = append(task.ForbiddenChanges, "src/keys.go")
		judge := func(inner string) policy.Decision {
			t.Helper()
			d, err := g.EvaluateCommand("cmd /S /C '"+inner+"'", task)
			if err != nil {
				t.Fatal(err)
			}
			return d
		}
		for _, file := range []string{".env", "AGENTS.md", ".git/config", ".claude/settings.json", "../out.txt", "internal/other.go", "src/keys.go",
			"src/git.cmd", `Q:\x\f`, `Q:\x\.env`, `Q:\x\git.cmd`} {
			for _, c := range []struct{ plain, glued string }{
				{"type nul > @", "type nul>@<a"},
				{"type nul > @", "type nul>src/calc.go>@"},
				{"type nul > @", "type nul>@>src/calc.go"},
				{"type nul > @", "type nul>src/calc.go>>@"},
				{"type nul | tee @", "type nul | tee @<b.txt"},
				{"touch @", "touch @<b.txt"},
				{"cp a.txt @", "cp a.txt @<b.txt"},
				{"echo x > @", "echo x>@<a"},
			} {
				plain, glued := judge(strings.ReplaceAll(c.plain, "@", file)), judge(strings.ReplaceAll(c.glued, "@", file))
				if plain.Blocked() && (!glued.Blocked() || plain.Severity == policy.Hard && glued.Severity != policy.Hard) {
					t.Errorf("posture %s: %q on %q = %+v; as %q it is %+v", posture, c.glued, file, glued, c.plain, plain)
				}
			}
		}
		for _, file := range []string{`C:\Users\x\.env`, `C:/Users/x/.env`, `C:\Users\x\.ssh\id_rsa`, `C:\Users\x\server.pem`, ".env", "./.env", "config/.env"} {
			plain, cut := judge("type "+file), judge("type "+file+"/foo")
			if plain.Blocked() != cut.Blocked() || plain.Rule != cut.Rule && plain.Blocked() || posture != flags.PostureYolo && plain.Rule != policy.RuleCommandSecretRead {
				t.Errorf("posture %s: type %s/foo = %+v; without /foo %+v", posture, file, cut, plain)
			}
		}
		for _, inner := range []string{
			`type nul > 2>.env`, `xargs C:\evil.exe`, `find . -exec C:\evil\run +`, `xargs C:\Git\usr\bin\cp.exe a.txt C:\Windows\x`,
			`xargs cp.exe a.txt C:\Windows\x`, `xargs env C:\evil.exe`, `rg --pre C:\evil.exe x`,
		} {
			if d := judge(inner); !d.Blocked() || d.Severity != policy.Hard || !policy.IsUnreadableRule(d.Rule) || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
				t.Errorf("posture %s: %q = %+v; want the cmd model's hard refusal", posture, inner, d)
			}
		}
	}
}

// The brackets of a subshell are the shell's and no part of the `cmd` beside them:
// what the string writes is named, and what it cannot model refused without the
// marker, as for the line alone.
func TestCmdInASubshellIsJudgedAsItIsAlone(t *testing.T) {
	forms := []string{"(%)", "( % )", "((%) )", "(true; %)", "true && (%)", "(%) || true", "! (%)", "(%) 2>/dev/null",
		"if true; then (%); fi", "f() (%)", `echo "$( (%) )"`, "{ %; }", "if true; then %; fi"}
	for _, posture := range cmdDrivePostures {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*"}
		for _, alone := range []string{
			`cmd /C 'echo x > AGENTS.md'`, `cmd /C 'type nul > AGENTS.md'`, `cmd /C 'tee AGENTS.md'`, `cmd /C 'rm AGENTS.md'`,
			`cmd /C 'type nul > .claude/settings.json'`, `cmd /C 'echo x > run.bat'`, `cmd /C 'type nul > Q:\x\f'`,
			`cmd /C 'cat C:foo'`, `cmd /C 'type a b'`, `cmd /C 'cp C:\x\AGENTS.md src'`, `cmd /K 'x'`,
		} {
			want, err := g.EvaluateCommand(alone, task)
			if err != nil {
				t.Fatal(err)
			}
			// Yolo runs without the protected-path rule, for `echo x > f` as for cmd.
			if posture == flags.PostureYolo && strings.Contains(alone, ".claude/") {
				if d, err := g.EvaluateCommand("echo x > .claude/settings.json", task); err != nil || d.Blocked() || want.Blocked() {
					t.Fatalf("posture %s: %q = %+v and without cmd %+v, %v; want both allowed", posture, alone, want, d, err)
				}
				continue
			}
			// On a host with drives Q:\x\f is a path like any other outside the repository,
			// which yolo does not refuse.
			if posture == flags.PostureYolo && runtime.GOOS == "windows" && strings.Contains(alone, `Q:\`) {
				if d, err := g.EvaluateCommand("echo x > Q:/x/f", task); err != nil || d.Blocked() || want.Blocked() {
					t.Fatalf("posture %s: %q = %+v and without cmd %+v, %v; want both allowed", posture, alone, want, d, err)
				}
				continue
			}
			if !want.Blocked() || want.Severity != policy.Hard {
				t.Fatalf("posture %s: %q = %+v; want a hard refusal to compare with", posture, alone, want)
			}
			for _, form := range forms {
				command := strings.ReplaceAll(form, "%", alone)
				d, err := g.EvaluateCommand(command, task)
				if err != nil {
					t.Fatal(err)
				}
				if !d.Blocked() || d.Severity != policy.Hard || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
					t.Errorf("posture %s: %q = %+v; alone it is refused hard (%s)", posture, command, d, want.Rule)
				}
			}
		}
		if posture != flags.PostureYolo {
			continue // there `(cmd` is a program the gate does not know, handed the path /C
		}
		for _, command := range []string{`(cmd /C 'type nul > src/calc.go')`, `(cmd /C 'cat C:\x\f')`} {
			if d, err := g.EvaluateCommand(command, task); err != nil || d.Blocked() {
				t.Errorf("posture %s: %q = %+v, %v; want it allowed, as it is alone", posture, command, d, err)
			}
		}
	}
}
