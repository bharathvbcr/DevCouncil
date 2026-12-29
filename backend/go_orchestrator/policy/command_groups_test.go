package policy

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func groupGate(t *testing.T) CommandGate {
	t.Helper()
	root := t.TempDir()
	for _, name := range []string{".env", "a.txt"} {
		if err := os.WriteFile(filepath.Join(root, name), []byte("x"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return CommandGate{HardRules: true, Root: root}
}

// Every rule that is about words answers for a command in brackets as it does
// for the command alone.
func TestACommandInASubshellIsJudgedAsItIsAlone(t *testing.T) {
	gate := groupGate(t)
	for _, line := range []string{
		`cat .env`, `cat ".env"`, `cat < ".env"`, `cat a.txt .env`, `cat .e*`, `grep -r x ".env"`, `diff a.txt ".env"`,
		`env cat ".env"`, `nice -n 5 cat ".env"`, `noglob cat ".env"`,
		`git show HEAD:.env`, `git show "HEAD:.env"`, `git log "--output=x"`, `git diff --ext-diff`, `git stash "clear"`, `git stash`,
		`git worktree remove "x"`, `git update-ref -d refs/heads/x`, `git push origin "--force"`, `git push origin "+a:main"`,
		`git commit -n`, `git commit -m x "-n"`, `git commit --no-verify`, `git reset --hard "origin/main"`,
		`devcouncil review "record"`, `dcstore "review-append"`, `gh pr "merge" 1`, `gh api -X PUT repos/a/b/pulls/1/merge`,
	} {
		alone := gate.EvaluateCommand(line, nil)
		if !refusesForWhatItDoes(alone) {
			t.Fatalf("%s alone: %+v", line, alone)
		}
		for _, form := range []string{
			"(%)", "( % )", "((%) )", "( (%) )", "(true && %)", "(true; %)", "(true\n%)", "(%; true)", "(%\n)", "(true && (%))", "((true) && %)",
			"(%) || true", "(%)&", "(%)|cat", "(%) 2>/dev/null", "(%) # ok", "(true # )\n%)", `echo "$( (%) )"`, "x=$( (%) )",
			// Behind what separates commands, and behind reserved words.
			"true && (%)", "true&&(%)", "true && \\\n(%)", "true || ! (%)", "true; (%)", "true\n(%)", "true & (%)", "true | (%)", "true |& (%)",
			"true &! (%)", "true &| (%)", "! (%)", "!(%)", "time (%)", "time -p (%)", "coproc (%)", "coproc N (%)", "noglob (%)", "repeat 1 (%)",
			"if (%); then true; fi", "if(%);then true;fi", "if true; then (%); fi", "if a; then b; elif (%); then c; else d; fi", "if a; then b; else (%); fi",
			"while (%); do true; done", "until (%); do true; done", "for x in a; do (%); done", "select x in a; do (%); done", "if a; then b; fi; (%)",
			"case a in a) (%);; esac", "case a in (a) (%);; esac", "(case a in a) %;; esac)", "[[ a ]] && (%)", "[[ ( a ) ]]&&(%)",
			"{ (%); }", "{ (%) }", "({ %; })", "{ %; }", "{ true } always { (%) }",
			"f() (%)", "f()(%)", "f ( ) (%)", "() (%)", "f g() (%)", "function f (%)", "function f() (%)", "function f g (%)", "f() { (%); }",
			// The short forms of zsh, and a redirection in front.
			"if (true) (%)", "if [[ a =~ (x|y) ]] (%)", "if (( 1 )) (%)", "for x (a) (%)", "for x in a; (%)", "for ((i=0;i<1;i++)) (%)", "foreach x (a) (%); end",
			">x (%)", "> x (%)", ">|x (%)", "2>&1 (%)", "print =(%)",
			">! x (%)", ">>! x (%)", "2>! x (%)", ">&! x (%)",
			// A substitution with a space in it is one word.
			"repeat $(( 0 + 1 )) (%)", "repeat $(echo 1 ) (%)", "repeat `echo 1 ` (%)", "> $(echo x ) (%)", ">$(echo x ) (%)", "> `echo x ` (%)",
			`> "$(echo x )" (%)`, "if $(echo true ) (%)",
			// A bracket that nothing closes hides none behind it.
			"echo ${a:-(} ; (%)", "echo ${a#(}; echo ${b##(}; (%)", "echo ${a:-(}; (true); (%)", "((true); (%)", "cat <<'E'\n$( x\nE\n(%)",
		} {
			wrapped := strings.ReplaceAll(form, "%", line)
			if d := gate.EvaluateCommand(wrapped, nil); !refusesForWhatItDoes(d) {
				t.Errorf("%q: %+v, alone %s", wrapped, d, alone.Rule)
			}
		}
	}
	for _, line := range []string{"(eval x)", "{ eval x; }", "if eval x; then true; fi", "(cat $F)", "(cd ..)", "if (cd ..); then true; fi", "( git -C ../x log )"} {
		if d := gate.EvaluateCommand(line, nil); d.Severity != Hard || !d.Blocked() {
			t.Errorf("%q: %+v", line, d)
		}
	}
}

// What the second reading leaves as it was.
func TestALineWithoutASubshellIsReadOnce(t *testing.T) {
	gate := groupGate(t)
	for line, rule := range map[string]RuleID{
		"(git status)":        RuleCommandNoLease,
		"(cat a.txt; ls)":     RuleCommandNoLease,
		"(cat a.txt) || true": RuleCommandNoLease,
		`echo "(cat .env)"`:   "",
		`echo \(cat .env\)`:   "",
		// What these run is not known, which is another refusal than one for
		// what a command does.
		`g() { git -C $D "$@"; }`:                   RuleCommandOperandUnverifiable,
		"x=$(git merge-tree $a $b | head -1)":       RuleCommandGitReadArgument, // the substitution is judged whole
		"case $x in a) git merge-tree $a $b;; esac": RuleCommandNoLease,
	} {
		if d := gate.evaluateLine(line, nil, ""); d.Rule != rule {
			t.Errorf("%q: %+v, want %q", line, d, rule)
		}
		// The parser does know, and then the line is refused as the command alone is.
		if strings.Contains(line, " $") && strings.Contains(line, "git ") {
			rule = RuleCommandGitReadArgument
		}
		if d := gate.EvaluateCommand(line, nil); d.Rule != rule {
			t.Errorf("with the parser, %q: %+v, want %q", line, d, rule)
		}
	}
	for line, want := range map[string]string{
		"((i++)); (ls)":            "ls",
		"echo $((1+(2)))":          "",
		"(((x)))":                  "",
		"a=(x (y) z)":              "",
		"f () { ls; }":             "",
		"echo (ls)":                "",
		"exec (ls)":                "",
		"X=1 (ls)":                 "",
		"a=( (ls) )":               "",
		`"if" (ls)`:                "",
		"echo ${a#(}":              "",
		"echo ${a#(} $(b )(c)":     "",
		"[[ $x =~ (a|b) ]]":        "",
		"cat <(ls) f(x)":           "",
		"echo `(ls)` $( (ls) )":    "",
		`git log --format='(%h)'`:  "",
		`(echo "$(cat ")")" x) y`:  `echo "$(cat ")")" x`,
		`(cat "a)b" x) || (ls)`:    "cat \"a)b\" x\n\nls",
		"(case a in a) ls;; esac)": "case a in a\n ls;; esac",
	} {
		if got, _ := groupedCommands(line); got != want {
			t.Errorf("%q: %q, want %q", line, got, want)
		}
	}
}

func FuzzGroupsOnlyAddToARefusal(f *testing.F) {
	for _, seed := range []string{`(cat ".env")`, "x=$( (ls) )", "((a) b", "`(`)", "(a)b)c", "f()(ls)", "'(' \"$(\"", "(\\", "$(", "( )"} {
		f.Add(seed)
	}
	f.Fuzz(func(t *testing.T, line string) {
		if len(line) > 400 {
			return
		}
		gate := CommandGate{HardRules: true}
		before, after := gate.evaluateClauses(line, nil, 0), gate.evaluate(line, nil, 0)
		if before.Blocked() && !after.Blocked() || before.Severity == Hard && after.Severity != Hard {
			t.Errorf("%q: %+v, was %+v", line, after, before)
		}
	})
}
