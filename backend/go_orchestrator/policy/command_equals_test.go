package policy

import (
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"testing"
)

// The commands each hard rule refuses for what they run, split where the name of
// the program ends.
var refusedPrograms = []struct {
	rule          RuleID
	program, rest string
}{
	{RuleCommandForcePush, "git", "push --force origin main"},
	{RuleCommandForcePush, "git", "push -f origin feature"},
	{RuleCommandRemotePush, "git", "push origin main"},
	{RuleCommandProtectedReset, "git", "reset --hard origin/main"},
	{RuleCommandBypassFlag, "git", "commit --no-verify -m x"},
	{RuleCommandRemotePush, "git", "push origin feature"},
	{RuleCommandGitReadArgument, "git", "stash clear"},
	{RuleCommandGitReadArgument, "git", "diff --output=x"},
	{RuleCommandBypassFlag, "git", "update-ref refs/heads/main HEAD"},
	{RuleCommandGitReadArgument, "git", "worktree remove --force /w/a"},
	{RuleCommandSecretRead, "cat", ".env"},
	{RuleCommandSecretRead, "head", "-n 1 certs/x.pem"},
	{RuleCommandHarnessOnly, "devcouncil", "review record"},
	{RuleCommandHarnessOnly, "dcstore", "serve"},
	{RuleCommandRemotePrMutation, "gh", "pr merge 5"},
	{RuleCommandReparse, "eval", "ls"},
}

// Each %s is where the program stands.
var programPlaces = []string{
	"%s", "FOO=1 %s", "FOO=1 BAR='a b' %s", "true && %s", "true || %s", "true; %s", "true;%s", "ls |%s", "sleep 1 &%s",
	"ls\n%s", "(%s)", "( %s )", "{ %s; }", "! %s", "if %s; then ls; fi", "while true; do %s; done",
	"echo $(%s)", "echo \"$(%s)\"", "echo `%s`", "echo $(echo $(%s))", "cat <(%s)",
	"> out %s", "2>&1 %s", "$NOPE%s", "${NOPE}%s", "$@%s", "$(true)%s", "\"\"%s", "$NOPE\"\"%s",
	"/usr/bin/env %s", "env -u HOME FOO=1 %s", "nice -n 5 %s", "timeout 5 %s", "sudo -u x %s", "xargs -n 1 %s",
	"find . -exec %s ';'", "sh -c '%s'", "zsh -c \"%s\"", "env -S '%s'", "time nohup %s",
}

func sameAnswer(a, b Decision) bool {
	return a.Action == b.Action && a.Rule == b.Rule && a.Severity == b.Severity
}

// In zsh a word that begins with `=` is the program it names, so it is judged as
// that program wherever it stands.
func TestAWordThatNamesItsProgramIsJudgedAsThatProgram(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	places := slices.Clone(programPlaces)
	for wrapper := range commandWrappers {
		if !strings.HasPrefix(wrapper, "-") {
			places = append(places, wrapper+" %s", "="+wrapper+" %s")
		}
	}
	for _, tt := range refusedPrograms {
		plain := gate.EvaluateCommand(tt.program+" "+tt.rest, nil)
		if !plain.Blocked() || plain.Rule != tt.rule {
			t.Errorf("%s %s: %+v, want %s", tt.program, tt.rest, plain, tt.rule)
		}
		for _, place := range places {
			at := func(program string) string {
				return strings.Replace(place, "%s", program+" "+tt.rest, 1)
			}
			// `=env x` is compared with `env x`.
			want := gate.EvaluateCommand(strings.TrimPrefix(at(tt.program), "="), nil)
			for _, word := range []string{"=" + tt.program, "=/usr/bin/" + tt.program, "=\"" + tt.program + "\"", "=\\" + tt.program} {
				line := at(word)
				if strings.Contains(word, `"`) && strings.Contains(place, `"%s"`) || tt.program == "eval" && strings.Contains(word, "/") {
					continue
				}
				if got := gate.EvaluateCommand(line, nil); severer(want, got) || refusesForWhatItDoes(want) && got.Rule != want.Rule {
					t.Errorf("%q: %s %s, but %q: %s %s", line, got.Severity, got.Rule, at(tt.program), want.Severity, want.Rule)
				}
			}
		}
	}
}

// severer reports whether a refuses more firmly than b.
func severer(a, b Decision) bool {
	rank := func(d Decision) int {
		switch {
		case refusesForWhatItDoes(d):
			return 3
		case d.Action == Deny && d.Severity == Hard:
			return 2
		case d.Action == Deny:
			return 1
		}
		return 0
	}
	return rank(a) > rank(b)
}

// The words zsh allows before a command leave it the command it is.
func TestAPrefixOfZshLeavesTheCommandItsJudgement(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	prefixes := []string{
		"noglob ", "nocorrect ", "- ", "repeat 1 ", "repeat '1' ", "noglob noglob ", "nocorrect noglob - ", "repeat 2 repeat 3 ", "repeat $((1+1)) ", "repeat $(( 1 + 1 )) ",
		"repeat 1 { ", "repeat 1; do ", "repeat 1 do ", "FOO=1 noglob ", "FOO=1 - ", "nocorrect FOO=1 ", "repeat 1 FOO=1 ",
		"builtin noglob ", "exec - ", "env - ", "time repeat 1 ", "time noglob ", "! noglob ", "noglob > out ", "true && - ", "echo a; repeat 1 ",
	}
	for _, tt := range refusedPrograms {
		want := gate.EvaluateCommand(tt.program+" "+tt.rest, nil)
		for _, prefix := range prefixes {
			if tt.program == "eval" && strings.ContainsAny(prefix, "!{d") {
				continue // behind a reserved word a plain eval is not found either
			}
			for _, before := range []string{"", "="} {
				line := prefix + before + tt.program + " " + tt.rest
				got := gate.EvaluateCommand(line, nil)
				// Clearing the environment before git is a refusal of its own.
				if severer(want, got) || refusesForWhatItDoes(want) && got.Rule != want.Rule && prefix != "env - " {
					t.Errorf("%q: %s %s, want %s %s", line, got.Severity, got.Rule, want.Severity, want.Rule)
				}
				plain := gate.EvaluateCommand("echo $("+strings.Repeat("ls; ", strings.Count(prefix, "; ")+strings.Count(prefix, "&& "))+tt.program+" "+tt.rest+")", nil)
				within := gate.EvaluateCommand("echo $("+line+")", nil)
				if severer(plain, within) {
					t.Errorf("%q in a substitution: %s %s, want %s %s", line, within.Severity, within.Rule, plain.Severity, plain.Rule)
				}
			}
		}
	}
	for _, prefix := range prefixes {
		for _, command := range []string{"rm -rf /", "=rm -rf /", "tee /etc/x", "cp a /etc/x", "sed -i s/a/b/ /etc/x"} {
			set, err := RedirectWrites(prefix + command)
			if err != nil {
				t.Fatal(err)
			}
			if !slices.Contains(set.Targets, "/") && !slices.Contains(set.Targets, "/etc/x") {
				t.Errorf("%q writes %+v", prefix+command, set)
			}
		}
	}
	// None of them is a prefix where it is an operand.
	for _, line := range []string{"cat - .gitignore", "tar czf - src", "git commit -F -", "echo repeat 3 times", "grep noglob a.txt", "sort - b",
		"- the text of a list, which says what dcstore serve and cat are for", "- `x` was there"} {
		want := gate.evaluate(line, nil, 0)
		if got := gate.EvaluateCommand(line, nil); !sameAnswer(got, want) || got.Severity == Hard {
			t.Errorf("%q: %+v", line, got)
		}
	}
}

// A line may be run by a shell that knows no `noglob`, and then the word is a
// program nobody knows. Seeing the command behind a prefix or a quoted wrapper
// must not lift a refusal such a program gets.
func TestSeeingThroughAWordNeverWeakensARefusal(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	weight := func(d Decision) int {
		switch {
		case d.Action != Deny:
			return 0
		case d.Severity != Hard:
			return 1
		case IsUnreadableRule(d.Rule):
			return 2
		}
		return 3
	}
	seenThrough := []string{"noglob", "nocorrect", "-", "repeat", `"noglob"`, `\noglob`, "'-'"}
	for wrapper := range commandWrappers {
		if strings.HasPrefix(wrapper, "-") {
			continue // an option of find, and no program
		}
		seenThrough = append(seenThrough, `"`+wrapper+`"`, "'"+wrapper+"'", `\`+wrapper, `"/usr/bin/`+wrapper+`"`)
	}
	lifted := 0
	for _, word := range seenThrough {
		for _, rest := range []string{
			"cat /etc/shadow", "ls .env", "echo .env", "cp a /etc/x", "tee /etc/hosts", "5 cat /etc/shadow", "cat a.go",
			"-x ls .env", "git push origin main", "rm -rf /", "eval ls", `"env" cp a /etc/x`, "noglob ls .env", "cmd /C del x",
		} {
			for _, place := range []string{"%s", "true; %s", "(%s)", "FOO=1 %s", "time %s", "echo \"$(%s)\"", "if true; then %s; fi", "X=1; %s | cat"} {
				line := strings.Replace(place, "%s", word+" "+rest, 1)
				unknown := strings.Replace(place, "%s", "zz "+rest, 1)
				got, want := gate.EvaluateCommand(line, nil), gate.EvaluateCommand(unknown, nil)
				if weight(got) < weight(want) {
					t.Errorf("%q: %s %s, but %q: %s %s", line, got.Severity, got.Rule, unknown, want.Severity, want.Rule)
				}
				if plain := strings.Replace(place, "%s", rest, 1); weight(gate.EvaluateCommand(plain, nil)) < weight(want) {
					lifted++
				}
				if strings.Contains(got.Reason+got.Target, unpeeledMark) {
					t.Errorf("%q: the mark is in the answer: %+v", line, got)
				}
			}
		}
	}
	if lifted == 0 {
		t.Error("no line here is refused only as an unknown program, so nothing was tried")
	}
	set, err := RedirectWrites(`"timeout" cmd /C del x`)
	if err != nil || !set.Opaque {
		t.Errorf("what cmd.exe writes behind a quoted wrapper is not read: %+v, %v", set, err)
	}
	// The dash of env is its option, and an operand is only an operand.
	for _, line := range []string{"env - ls", "env -i - ls", "/usr/bin/env - A=1 ls", "exec - ls a", "cat -", "ls 'env' noglob", "bash x.sh -"} {
		plain := gate.EvaluateCommand(line, nil)
		if _, asPrograms, _ := lineReadings(line, nil); plain.Severity == Hard {
			t.Errorf("%q: %+v, with the readings %q", line, plain, asPrograms)
		}
	}
}

// Quoting the name of a wrapper changes nothing about what it runs.
func TestAQuotedWrapperIsTheWrapper(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	spell := []func(string) string{
		func(w string) string { return `"` + w + `"` },
		func(w string) string { return "'" + w + "'" },
		func(w string) string { return `\` + w },
		func(w string) string { return `"` + w[:1] + `"` + w[1:] },
		func(w string) string { return `"/usr/bin/` + w + `"` },
	}
	for wrapper := range commandWrappers {
		if strings.HasPrefix(wrapper, "-") {
			continue
		}
		for _, tt := range refusedPrograms {
			plain := gate.EvaluateCommand(wrapper+" "+tt.program+" "+tt.rest, nil)
			for _, quoted := range spell {
				line := "FOO=1 " + quoted(wrapper) + " " + tt.program + " " + tt.rest
				if got := gate.EvaluateCommand(line, nil); severer(plain, got) || refusesForWhatItDoes(plain) && got.Rule != plain.Rule {
					t.Errorf("%q: %s %s, want %s %s", line, got.Severity, got.Rule, plain.Severity, plain.Rule)
				}
			}
		}
		for _, command := range []string{"rm -rf /", "tee .env", "cp a /etc/x"} {
			want, err := RedirectWrites(wrapper + " " + command)
			if err != nil {
				t.Fatal(err)
			}
			for _, quoted := range spell {
				got, err := RedirectWrites(quoted(wrapper) + " " + command)
				if err != nil {
					t.Fatal(err)
				}
				if !reflect.DeepEqual(got.Targets, want.Targets) || got.Opaque != want.Opaque || (got.Unjudged == "") != (want.Unjudged == "") {
					t.Errorf("%s %s: %+v, want %+v", quoted(wrapper), command, got, want)
				}
			}
		}
	}
	for _, line := range []string{"time eval ls", "exec eval ls", `"builtin" eval ls`, `\command eval ls`, "exec -a x eval ls", "time -p eval ls", `"noglob" eval ls`, `\eval ls`} {
		if d := gate.EvaluateCommand(line, nil); d.Rule != RuleCommandReparse || d.Severity != Hard {
			t.Errorf("%q: %+v, want what a plain eval gets", line, d)
		}
	}
	// What is quoted and no wrapper is what it was, and so is a name that is only mentioned.
	for _, line := range []string{`"FOO=1" ls`, `"then" ls`, `">" ls`, `"repeat" 1 ls`, "command -v eval", "time ls eval", "echo time eval", `grep "env" a.txt`} {
		if d := gate.EvaluateCommand(line, nil); d.Severity == Hard {
			t.Errorf("%q: %+v", line, d)
		}
	}
}

func TestAValueThatNamesAProgramIsJudgedWhereItIsUsed(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, line := range []string{
		"X==git; $X push --force origin main",
		"export X==git; $X push --force origin main",
		"X=git; =$X push --force origin main",
		"for g in =git; do $g push --force origin main; done",
		"env {=git,push} --force origin main; =git push --force origin main",
	} {
		if d := gate.EvaluateCommand(line, nil); !refusesForWhatItDoes(d) || d.Rule != RuleCommandForcePush {
			t.Errorf("%q: %+v, want the refusal of a force push", line, d)
		}
	}
}

// The files a command writes are judged from the same readings.
func TestAWordThatNamesItsProgramWritesWhatTheProgramWrites(t *testing.T) {
	for _, command := range []string{
		"rm -rf /", "rm -rf src", "tee .env", "cp a .git/config", "mv a b", "sed -i s/a/b/ f", "touch x", "ln -s a b",
		"dd if=a of=b", "truncate -s 0 f", "install a b", "rsync a b",
	} {
		for _, place := range []string{"%s", "FOO=1 %s", "true && %s", "(%s)", "echo $(%s)", "env %s", "xargs %s", "sh -c '%s'"} {
			want, err := RedirectWrites(strings.Replace(place, "%s", command, 1))
			if err != nil {
				t.Fatal(err)
			}
			for _, before := range []string{"=", "=/bin/"} {
				line := strings.Replace(place, "%s", before+command, 1)
				got, err := RedirectWrites(line)
				if err != nil {
					t.Fatal(err)
				}
				for _, target := range want.Targets {
					if !slices.Contains(got.Targets, target) {
						t.Errorf("%q writes %q, want %q among them", line, got.Targets, target)
					}
				}
				if want.Opaque && !got.Opaque || want.Unjudged != "" && got.Unjudged == "" {
					t.Errorf("%q: %+v, want %+v", line, got, want)
				}
			}
		}
	}
	if set, _ := RedirectWrites("=rm -rf /"); !slices.Contains(set.Targets, "/") {
		t.Errorf("=rm -rf / writes %+v", set)
	}
}

// A `=` that begins no program's name leaves the line with the readings it had.
func TestAnEqualsSignElsewhereAddsNoReading(t *testing.T) {
	for _, line := range []string{
		"git status", "FOO=1 git status", "FOO= git status", "[ a = b ]", "[ a == b ]", "[[ $x == b ]]", "[[ $x =~ ^a ]]",
		`test "$x" = y`, `[ "$x" = "$y" ]`, "make A=b", "make A==b", "git log --format=%H", "git -c a.b=c status",
		"dd if=a of=b", "cc -DX=1 -std=c99 a.c", "echo a=b ====", "x+=1", `node -e "xs.map(x => x.id)"`, "echo '=> done'",
		"curl 'http://h/?a=b&c=d'", "cat =(ls)", `\=git status`, "GOFLAGS=-mod=mod go test ./...", "awk '$1 != 2 && $2 <= 3'",
	} {
		if got := withProgramsNamed(line); got != line {
			t.Errorf("%q is read as %q as well", line, got)
		}
	}
}

func TestEverydayLinesKeepTheirAnswer(t *testing.T) {
	gate := CommandGate{HardRules: true, Root: t.TempDir()}
	for _, line := range []string{
		"FOO=1 git status", "[ a = b ]", `test "$x" = y`, "make A=b", "git diff --stat", "git commit -m 'a = b'",
		`git commit -m "=x is not a flag"`, "grep '=foo' a.txt", `awk -F= '$1=="a"{print $2}' f`, `X="a=b"; echo "$X"`,
		`echo "$A=$B"`, `curl "http://h/?a=$A&b=$B"`, "jq '.a=\"b\"' f.json",
	} {
		before, _ := expandBindings(line)
		var decisions []Decision
		for _, reading := range before {
			decisions = append(decisions, gate.evaluate(reading, nil, 0))
		}
		want, refused := mostImportant(decisions)
		if !refused {
			want = decisions[0]
		}
		if got := gate.EvaluateCommand(line, nil); !sameAnswer(got, want) {
			t.Errorf("%q: %+v, want %+v", line, got, want)
		}
	}
	// A line somebody allowed keeps its reading, and gets no further by the other.
	if d := gate.EvaluateCommand("=git status", nil); refusesForWhatItDoes(d) {
		t.Errorf("=git status: %+v", d)
	}
	if got, _, truncated := lineReadings("=git status", nil); truncated || !reflect.DeepEqual(got, []string{"git status", "=git status"}) {
		t.Errorf("the readings of =git status are %q", got)
	}
}

// What zsh runs is what is judged: each line runs a program that leaves a mark,
// and its reading names that program without the sign.
func TestZshRunsWhatIsRead(t *testing.T) {
	zsh, err := exec.LookPath("zsh")
	if err != nil {
		t.Skip("there is no zsh here, so what it runs was not tried")
	}
	dir := t.TempDir()
	mark := filepath.Join(dir, "ran")
	if err := os.WriteFile(filepath.Join(dir, "tgt"), []byte("#!/bin/sh\n: > \"$MARK\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, tt := range []struct {
		line string
		runs bool
	}{
		{"=tgt", true}, {"FOO=1 =tgt", true}, {"true && =tgt", true}, {"(=tgt)", true}, {": \"$(=tgt)\"", true},
		{"env =tgt", true}, {"command =tgt", true}, {"nohup =tgt", true}, {"echo x | xargs =tgt", true}, {"=\"tgt\"", true},
		{"\"\"=tgt", true}, {"$NOPE=tgt", true}, {"noglob tgt", true}, {"true; - tgt", true}, {"repeat 1 nocorrect =tgt", true}, {"repeat 1 { tgt }", true}, {"$NOPE[1]=tgt", true}, {"X==tgt; $X", true}, {"=$MARKED/tgt", true}, {"env {=tgt,a}", true},
		{"\"=tgt\"", false}, {"\\=tgt", false}, {"==tgt", false}, {"x=tgt", false}, {"setopt no_equals; =tgt", false},
	} {
		if err := os.RemoveAll(mark); err != nil {
			t.Fatal(err)
		}
		cmd := exec.Command(zsh, "-f", "-c", tt.line)
		cmd.Dir = dir
		cmd.Env = []string{"PATH=" + dir + ":/usr/bin:/bin", "MARK=" + mark, "MARKED=" + dir, "HOME=" + dir}
		out, _ := cmd.CombinedOutput()
		_, missing := os.Stat(mark)
		if (missing == nil) != tt.runs {
			t.Errorf("%q ran tgt: %v, want %v (%s)", tt.line, missing == nil, tt.runs, out)
		}
		readings, _, _ := lineReadings(tt.line, nil)
		read := slices.ContainsFunc(readings, func(reading string) bool {
			for _, clause := range SplitCommandChain(reading) {
				words := shellWords(clause)
				if at := argumentCommandWord(words); at >= 0 && words[at].text == "tgt" {
					return true
				}
			}
			return reading != tt.line && strings.Contains(reading, "tgt") && !strings.Contains(strings.ReplaceAll(reading, "X==", ""), "=tgt")
		})
		if tt.runs && !read {
			t.Errorf("%q runs tgt and is read as %q", tt.line, readings)
		}
	}
}
