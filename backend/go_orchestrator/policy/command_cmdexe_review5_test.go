package policy

import (
	"reflect"
	"testing"
)

// R5: only a word in command position names cmd: the first word of each
// clause, the program a wrapper, launcher or find -exec runs, and the same
// inside a live substitution. A path argument ending in cmd (Go's cmd/
// directory) is an argument, so the backstop does not read it as cmd.exe.
func TestNamesCmdProgramReadsOnlyCommandPosition(t *testing.T) {
	for _, line := range []string{
		"cmd /C x",
		"CMD.EXE. /c x",
		`C:\Windows\System32\CMD.EXE. /C x`,
		"C:/Windows/System32/cmd.exe /C x",
		"cmd.exe::$DATA /C x",
		"cd x && cmd /C x",
		"ls; cmd",
		"echo x | cmd",
		"ls & cmd",
		"ls\ncmd",
		"ls || cmd",
		"FOO=1 cmd /C x",
		"env -i cmd",
		"xargs -n 1 cmd",
		"timeout 5 cmd",
		"gsudo cmd",
		"conhost cmd.exe",
		"conhost.exe. cmd",
		`'conhost.exe::$DATA' cmd`,
		`C:\Windows\System32\conhost.exe. cmd`,
		"env.exe. cmd",
		"xargs xargs xargs xargs xargs xargs xargs xargs xargs cmd",
		"find . -exec cmd /C x ';'",
		"echo $(cmd /C x)",
		"echo `cmd /C x`",
		"echo \"$(ls; cmd /C x)\"",
		"(cmd /C x)",
		"( (true); (cmd /C x) )",
		"echo $( (cmd /C x) )",
		"true && (cmd /C x) || true",
		"f() (cmd /C x)",
	} {
		if !NamesCmdProgram(line) {
			t.Errorf("%q: cmd is in command position; want it named", line)
		}
	}
	for _, line := range []string{
		"go vet ./cmd",
		"ls cmd",
		"go test ./cmd/...",
		"go build ./cmd/...",
		"cd cmd",
		"echo cmd",
		"ls C:/Windows/System32/CMD.EXE.",
		"rg cmd.exe src",
		"xargs grep cmd",
		"find . -name cmd.exe",
		"git log -- cmd/devcouncil",
		"echo 'cmd /C x'",
		"echo $(ls cmd)",
		"(go vet ./cmd)",
		"(cd cmd && ls)",
		"echo '(cmd /C x)'",
		"xargs xargs xargs xargs xargs xargs xargs xargs xargs echo hi",
	} {
		if NamesCmdProgram(line) {
			t.Errorf("%q: cmd is only an argument; want it not named", line)
		}
	}
}

// R5: xargs's BSD value options (-J, -R, -S) and -d take the next word, so the
// write rung reads the program after the value, not the value as the program.
func TestXargsValueOptionsLeaveTheProgramToTheWriteRung(t *testing.T) {
	for _, tc := range []struct {
		input    string
		targets  []string
		unjudged bool
	}{
		{"xargs -d '\\n' rm", nil, true},
		{"xargs -d '\\n' grep -l x", nil, false},
		{"xargs -J % cp % dst", []string{"dst"}, true},
		{"xargs -J % cp % ../outside", []string{"../outside"}, true},
		{"xargs -J % grep x %", nil, false},
		{"xargs -R 1 rm", nil, true},
		{"xargs -R 1 grep x", nil, false},
		{"xargs -S 255 rm", nil, true},
		{"xargs -S 255 grep x", nil, false},
	} {
		set, err := RedirectWrites(tc.input)
		if err != nil {
			t.Errorf("RedirectWrites(%q): %v", tc.input, err)
			continue
		}
		got := set.Targets
		if len(got) == 0 && len(tc.targets) == 0 {
			got = tc.targets
		}
		if !reflect.DeepEqual(got, tc.targets) || set.Opaque || (set.Unjudged != "") != tc.unjudged {
			t.Errorf("RedirectWrites(%q) = %q opaque=%v unjudged=%q; want %q unjudged=%v",
				tc.input, set.Targets, set.Opaque, set.Unjudged, tc.targets, tc.unjudged)
		}
	}
}
