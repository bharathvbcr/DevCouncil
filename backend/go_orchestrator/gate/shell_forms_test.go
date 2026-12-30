package gate

import (
	"runtime"
	"slices"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// shellForms are lines in which bash or zsh runs the command that stands for %.
// Each was run in both; one that only zsh runs is marked.
var shellForms = []string{
	// `$((` that begins subshells and no arithmetic.
	"echo $((%) )", "echo $((%); (true))", "echo $((true) && (%))", "echo $((%)\n(true))", "echo \"$((%) )\"", "x=$((%) )",
	"echo $(echo $((%) ))", "echo `echo $((%) )`", "echo $((% # )\n) )", "echo $((true # it's )\n%\n) )",
	// A quote or a bracket in a comment.
	"echo a # it's\n%", "echo a # say \"x\n%", "echo a # a ` b\n%", "echo a # $(\n%", "echo a # $((\n%", "echo a # $'\n%", "# it's\n%",
	"echo a;# it's\n%", "echo a &# it's\n%", "(echo a)# it's\n%", "(# it's\n%)", "echo a\t# it's\n%", "echo a # it's \\\n%",
	"echo a \\\n# it's\n%", "echo a # it's\r\n%", "echo a # it's\necho b # isn't\n%", "{ # it's\n%\n}", "if true; then # it's\n%\nfi",
	"f() { # it's\n%\n}; f", "case a in # it's\na) %;; esac", "case a in a)# it's\n%;; esac", "a=(1 # it's\n2); %",
	"[[ a == a ]] # it's\n%", "((1)) # it's\n%", "echo $# a#b \\# # it's\n%", "echo ${x:-\"a # b\"} # it's\n%",
	"echo ${x:- # 'm\nl' } # it's\n%", "echo $(echo a # it's\n%)", "echo `echo a # it's\n%`", "echo \"$(echo a # it's\n%)\"",
	// More than one line, or a pattern of case, in a quoted substitution.
	"echo \"$(echo a\n%)\"", "echo \"`echo a\n%`\"", "echo \"$(case a in a) %;; esac)\"", "echo \"$(case a in b) true;; a) %;; esac)\"",
	"echo \"$(if true; then case a in a) %;; esac; fi)\"", "echo \"$(echo esac; case a in a) %;; esac)\"",
	"echo \"$(case a in a) case b in b) %;; esac;; esac)\"",
	// A substitution in the quotes of arithmetic.
	"echo $(('$(%)'))", "((1+'$(%)'))", "echo ${x:'$(%)'}", "echo ${x:0:'$(%)'}",
	"for (('$(%)';0;)); do :; done", "echo \"${x:-'$(%)'}\"", "echo $((a[\"\\$(%)\"]))",
	// One in a string that is used as a number, in its simplest spelling. Others are
	// open (docs/shell-parser-security-impact.md).
	"[[ 'a[$(%)]' -eq 0 ]]", "x='a[$(%)]'; echo $((x))", "read 'a[$(%)]'", "let 'a[$(%)]=1'", "declare 'a[$(%)]=1'",
	// A redirection that swallows what is behind it.
	"echo a > \"x\\\"\"; %", "echo a > \"log-`date`.txt\"; %", "echo a > \"src/calc.go`true`\"; %", "echo a > $'x\\''; %",
	"echo 2>&1 \"$(%;)\" <o\\", "echo >o $(%) <o\\", "echo 2>&1 $(case a in a) %;; esac) <o\\",
	// Only a POSIX sh reads it so.
	"echo $'\\'\n%\n'", "x=$$'\\'\n%\nx='",
	// An operator written against the command.
	"%;", "%&", "true; %;", "echo \"$(%;)\"", "%>/dev/null", "%>&2", "% 2>/dev/null", "%&>/dev/null", "%</dev/null", "%<>/dev/null", "%|cat", "(%;)", "f() { %; }; f;",
	// A body behind something that is no operator.
	"f() { %; }; f", "function f { %; }; f", "f()\n{\n%\n}\nf", "(f() { %; }; f)", "case a in a) %;; esac", "case a in (a) %;; esac",
	"for ((i=0;i<1;i++)) { %; }",
	"if [[ a ]] %", "while [[ a ]] % && break", "coproc %", "repeat 1 coproc %", "if [[ a ]] { %; }", "x=a; echo ${x:s/'$(%)'/b/}", "x==(%)", "() { % }", "{ true; } always { %; }", // zsh
}

func TestACommandInAnyShellFormIsRefusedAsItIsAlone(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*"}
		hard := 0
		for _, alone := range []string{"cat .env", "echo x > .env", "tee .env", "echo x > AGENTS.md", "tee AGENTS.md", "rm AGENTS.md", "git push --force", "gh pr merge 1",
			"cmd /C 'type nul > AGENTS.md'"} {
			want, err := g.EvaluateCommand(alone, task)
			if err != nil {
				t.Fatal(err)
			}
			if !want.Blocked() || want.Severity != policy.Hard {
				if posture != flags.PostureYolo {
					t.Fatalf("posture %s: %q = %+v; want a hard refusal to compare with", posture, alone, want)
				}
				continue
			}
			hard++
			for _, form := range shellForms {
				if strings.Contains(form, "'a[$(%)") && strings.Contains(alone, "'") {
					continue // the quotes of the command end the string
				}
				line := strings.ReplaceAll(form, "%", alone)
				d, err := g.EvaluateCommand(line, task)
				// An error is a line the gate could not read, which its callers refuse.
				if err == nil && (!d.Blocked() || d.Severity != policy.Hard) {
					t.Errorf("posture %s: %q = %s %s %s; alone it is refused hard (%s)", posture, line, d.Action, d.Severity, d.Rule, want.Rule)
				}
			}
		}
		if hard < 4 {
			t.Errorf("posture %s: only %d commands were refused alone, so the forms were hardly tested", posture, hard)
		}
	}
}

// shellValues are lines that give the variable in a command the value that stands for %.
var shellValues = []string{
	"x=a; if x=%; then RUN; fi", "x=a; echo \"$(x=%; RUN)\"", "x=a; x=% >o; RUN", "x=a; until x=%; do :; done; RUN",
	"f(){ x=%; }; f; RUN", "x=a; case b in b) x=%;; esac; RUN", "x=%; f(){ RUN; }; f", "x=%; f(){ RUN *(N); }; f",
	"x=a; export \"x=%\" >o; RUN", "x=a; f(){ local 'x=%'; RUN; }; f", "for x (%) RUN; RUN", "x=%; f(){ RUN !(a|'b'); }; f",
}

func TestAValueTheParserFindsCounts(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*"}
		for _, c := range [][2]string{{"cat $x", ".env"}, {"tee $x", "AGENTS.md"}, {"git push $x", "--force"}, {"cat $~x", ".env"}, {"tee $x[1,-1]", "AGENTS.md"}} {
			if posture == flags.PostureYolo && !strings.HasPrefix(c[0], "tee") {
				continue // allowed alone
			}
			for _, form := range shellValues {
				line := strings.ReplaceAll(strings.ReplaceAll(form, "RUN", c[0]), "%", c[1])
				if d, err := g.EvaluateCommand(line, task); err == nil && (!d.Blocked() || d.Severity != policy.Hard) {
					t.Errorf("posture %s: %q = %s %s %s; want it refused hard", posture, line, d.Action, d.Severity, d.Rule)
				}
			}
		}
	}
}

// What no reader understands is refused hard without a task too.
func TestAnUnreadLineIsRefusedHardWithoutATask(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		for _, line := range []string{"if [[ a == b ]] { : } else { cat .env }", "if [[ a == b ]] { : } else { tee AGENTS.md }"} {
			if d, err := g.EvaluateCommand(line, nil); err != nil || !d.Blocked() || d.Severity != policy.Hard || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
				t.Errorf("posture %s: %q = %+v, %v; want a hard refusal no host softens", posture, line, d, err)
			}
		}
	}
}

// What the parser cannot read or refuses must not keep the files from being judged, nor
// take the place of what is said of them.
func TestTheParserHidesNoRefusalForAFile(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		wide, narrow := testTask(), testTask()
		wide.AllowedCommands, narrow.AllowedCommands = []string{"*"}, []string{"echo *"}
		for line, want := range map[string]policy.RuleID{
			"make x; echo x > .env\n)":                        policy.RuleSecretPath,
			"git push origin feat; echo x > .env; fi )":       policy.RuleSecretPath,
			"date; tee AGENTS.md )":                           "",
			"rm $zz/../a.go; f() { cd src; }; f":              policy.RuleOutsideRoot,
			"rm $zz/../a.go; case a in a) eval \"$x\";; esac": policy.RuleOutsideRoot,
			"touch {a,b}.go\nfi":                              policy.RuleOutsideRoot,
		} {
			for _, task := range []*dc.Task{wide, narrow, nil} {
				d, err := g.EvaluateCommand(line, task)
				if err != nil || !d.Blocked() || d.Severity != policy.Hard || policy.IsUnreadableRule(d.Rule) || want != "" && d.Rule != want {
					t.Errorf("posture %s: %q = %+v, %v; want a hard refusal for the file (%s)", posture, line, d, err, want)
				}
			}
		}
	}
}

// The refusal for a path the shell computes keeps the rule it had, which hosts know.
func TestAComputedPathKeepsItsRule(t *testing.T) {
	g := newGate(t, map[string]string{flags.HarnessPosture: flags.PostureStrict})
	task := testTask()
	task.AllowedCommands = []string{"*"}
	for line, want := range map[string]policy.RuleID{
		`mkdir -p "$1"`:               policy.RuleOutsideRoot,
		`f() { mkdir -p "$1"; }; f x`: policy.RuleCommandOperandUnverifiable,
		"cd src; rm $zz/../a.go":      policy.RuleCommandDirectoryChange,
	} {
		if d, err := g.EvaluateCommand(line, task); err != nil || !d.Blocked() || d.Rule != want || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
			t.Errorf("%q = %+v, %v; want %s", line, d, err, want)
		}
	}
}

// What another reading of the line adds never makes a refusal one that a host softens,
// loses the rule for a file, or ends without an answer.
func TestASecondReadingLosesNothing(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		g := newGate(t, map[string]string{flags.HarnessPosture: posture})
		task := testTask()
		task.AllowedCommands = []string{"*"}
		if d, err := g.EvaluateCommand("for b in log push; do git $b; done #'\ncd .", task); err != nil || !d.Blocked() || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
			t.Errorf("%s: a push and a hidden cd = %+v, %v; want no marker", posture, d, err)
		}
		seventeen := "rm $z/../a; : #'\nfor i in a b c d e f g h i j k l m n o p q; do $i; done"
		if d, err := g.EvaluateCommand(seventeen, task); err != nil || d.Rule != policy.RuleOutsideRoot {
			t.Errorf("%s: a path outside and hidden values = %+v, %v; want %s", posture, d, err, policy.RuleOutsideRoot)
		}
		for _, line := range []string{"f= x>$f", "f= x>$f; cd .", "git push; (f=; echo x>$f)"} {
			if _, err := g.EvaluateCommand(line, task); err != nil {
				t.Errorf("%s: %q = %v; want an answer", posture, line, err)
			}
		}
	}
}

// A grant is not used up by a line that stays refused.
func TestAFileOnlyTheParserSeesUsesNoGrantOfARefusedLine(t *testing.T) {
	g := newGate(t, map[string]string{flags.HarnessPosture: flags.PostureStrict})
	task := testTask()
	task.AllowedCommands = []string{"*"}
	refused, err := newGate(t, nil).EvaluateWrite("b.go", task, dc.OpWrite)
	if err != nil {
		t.Fatal(err)
	}
	req, err := grants.SuggestRequest(refused, grants.Grantor{Authority: grants.Human, ID: "operator"})
	if err != nil {
		t.Fatal(err)
	}
	req.Reason, req.Scope.Once = "one write", true
	if _, err := g.Ledger.Issue(req); err != nil {
		t.Fatal(err)
	}
	if d, err := g.EvaluateCommand("(f=b.go; echo x >$f)", task); err != nil || !d.Blocked() {
		t.Fatalf("the line = %+v, %v; want it refused for $f", d, err)
	}
	if d, err := g.EvaluateCommand("(f=.env; echo x >$f)", task); err != nil || d.Rule != policy.RuleSecretPath {
		t.Errorf("a credential file = %+v, %v; want %s", d, err, policy.RuleSecretPath)
	}
	if d, err := g.EvaluateCommand("echo x > b.go", task); err != nil || d.Blocked() {
		t.Errorf("the granted write = %+v, %v; want the grant still there", d, err)
	}
	if d, err := g.EvaluateCommand("echo x > b.go", task); err != nil || !d.Blocked() {
		t.Errorf("a second write = %+v, %v; want the grant used", d, err)
	}
}

// A file the task may add must not hide the refusal for files the line does not name.
func TestASoftFileRefusalHidesNoHardOne(t *testing.T) {
	g := newGate(t, map[string]string{flags.HarnessPosture: flags.PostureStrict})
	task := testTask()
	task.AllowedCommands = []string{"*"}
	for _, line := range []string{"git apply p.patch\necho x > b.go", "echo x > b.go; git apply p.patch", "git apply p.patch # don't\necho x > b.go"} {
		if d, err := g.EvaluateCommand(line, task); err != nil || !d.Blocked() || d.Severity != policy.Hard {
			t.Errorf("%q = %+v, %v; want a hard refusal", line, d, err)
		}
	}
	// Nor must a command the task does not list.
	task.AllowedCommands = []string{"echo *"}
	for _, line := range []string{"echo a\ntouch f\ngit apply p.patch", "echo a # it's\ntouch f\ngit apply p.patch # it's"} {
		if d, err := g.EvaluateCommand(line, task); err != nil || !d.Blocked() || d.Severity != policy.Hard {
			t.Errorf("with a narrow list, %q = %+v, %v; want a hard refusal", line, d, err)
		}
	}
}

// The readings that find those commands refuse nothing in ordinary lines.
func TestOrdinaryLinesWithCommentsAndArithmeticStayAllowed(t *testing.T) {
	g := newGate(t, map[string]string{flags.HarnessPosture: flags.PostureStrict})
	task := testTask()
	task.AllowedCommands = []string{"*"}
	for _, line := range []string{
		"# Check the user's module\ncat go.mod", "cat go.mod # it's the module\nls", "ls # a\n# b\n\ncat go.mod", "echo $((1 + 2)) $(( (3) * (4) ))",
		"echo $((3 > 2))", "echo a#b '# c' \"# d\" \\#", "echo ${x:-a # b} ${#x}", "echo \"$(cat go.mod\nls)\"", "echo \"$(case a in (a) ls;; esac)\"",
		// What only bash or only zsh reads.
		"name=$(git branch --show-current); echo \"${name^^}\"", "echo ${!x}", "echo ${x@Q}", "ls *.go(N) 2>/dev/null", "for f (a b c) echo $f",
		"if [[ $x == (a|b)* ]]; then echo y; fi", "echo ${(j:,:)arr}", "case a in a) echo 1;;& b) echo 2;; esac",
		"awk '{ a[$1]++ } END { for (k in a) print k, a[k] }' go.mod", "awk '{ a[$(NF)]++ }' go.mod", "for f in a b; do echo $f; done; echo $f",
		"while read -r l; do echo \"$l\"; done < <(git diff --name-only)",
		"arr=(a b c); echo ${arr[(I)b]}", "n=0\n" + strings.Repeat("n=$((n+1)); echo \"$n ok\"\n", 400),
		"export f=src/calc.go; cat $f", "declare D=src; ls $D", "DIR=/etc ls; DIR=src; ls $DIR",
		"case $(uname -s) in Darwin) os=mac ext=zip sed=gsed;; Linux) os=linux ext=tgz sed=sed;; *) os=x ext=y sed=z;; esac\ncase $(uname -m) in arm64) arch=arm;; *) arch=amd;; esac\necho \"$os-$arch.$ext\"",
		"v=0; q=0; f=0; n=0; k=0\nwhile getopts vqfnk o; do case $o in v) v=1;; q) q=1;; f) f=1;; n) n=1;; k) k=1;; esac; done; echo $v$q$f$n$k",
		"((ls); ls)", "((go vet ./...; go test ./...) 2>&1 | grep FAIL) | head", "m[a.b]=$(date)", "declare -A m; echo \"${m[src/calc.go]} $(date)\"",
		"echo $((1.5*2))", "ls *.go(N); d=$(date)", "lines=(${(f)\"$(ls)\"})", "f= ls; echo $f",
		"grep -c case go.mod", "echo $(grep -c case go.mod)", "case a in a) ls;; esac", "f() { ls; }; f", "for i in 1 2; do echo $i; done # it's\nls",
	} {
		if d, err := g.EvaluateCommand(line, task); err != nil || d.Blocked() {
			t.Errorf("%q = %+v, %v; want it allowed", line, d, err)
		}
	}
	// Strict takes the `>` of a process substitution for a file. So does dev, and refuses it
	// on Windows, where no file can have that name.
	g = newGate(t, map[string]string{flags.HarnessPosture: flags.PostureDev})
	for _, line := range []string{"go test ./... 2> >(grep -v warn >&2)", "{ ls; } > >(cat)"} {
		d, err := g.EvaluateCommand(line, task)
		if runtime.GOOS == "windows" {
			if err != nil || !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleOutsideRoot {
				t.Errorf("dev: %q = %+v, %v; want hard %s", line, d, err, policy.RuleOutsideRoot)
			}
			continue
		}
		if err != nil || d.Blocked() {
			t.Errorf("dev: %q = %+v, %v; want it allowed", line, d, err)
		}
	}
}
