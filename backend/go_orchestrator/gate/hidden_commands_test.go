package gate

import (
	"runtime"
	"slices"
	"strconv"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// hiddenPayloads are commands with a refusal of their own, of each weight: a
// credential written, one read, a command that is only not allowed, and a write
// refused in every posture.
var hiddenPayloads = []string{"echo x > .env", "cat .env", "rm -r src", "tee AGENTS.md"}

// hidingWrappers are lines bash or zsh reads as `echo a` (or nothing) and then
// PAYLOAD, and that the gate read as text or as arithmetic. Each was run in
// bash 3.2 and zsh 5.9 with a payload that prints a file.
var hidingWrappers = []string{
	// `$((` that does not close as `))` around one balanced text is a subshell
	// inside a command substitution.
	"echo $((PAYLOAD) )",
	"echo \"$((PAYLOAD) )\"",
	"echo \"$((echo a);(PAYLOAD))\"",
	"echo $( ((PAYLOAD) ) )",
	// So is one that zsh cannot close, since it counts a bracket in quotes.
	"echo $((PAYLOAD '(' ))",
	"echo \"$((echo ')'; PAYLOAD))\"",
	"echo \"$((echo \\(; PAYLOAD))\"",
	// Bash 3.2 skips the comment that holds the brackets.
	"echo b # it's\necho \"$((echo a # ))\nPAYLOAD\n) )\"",

	// A comment ends with its line, whatever quote or bracket it holds.
	"echo a # it's\nPAYLOAD",
	"echo a # \"\nPAYLOAD",
	"echo a # $'\nPAYLOAD",
	"echo a # `\nPAYLOAD",
	"echo a # $(\nPAYLOAD",
	"echo a # \\\nPAYLOAD",
	"echo a # it's \\\nPAYLOAD",
	"echo a\t#it's\nPAYLOAD",
	"echo a \\\n# it's\nPAYLOAD",
	"#it's\nPAYLOAD",
	"echo a;# it's\nPAYLOAD",
	"echo a &# it's\nPAYLOAD",
	"echo a |# it's\nPAYLOAD",
	"(echo a)# it's\nPAYLOAD",
	"((1)) # it's\nPAYLOAD",
	"echo $(echo a) # it's\nPAYLOAD",
	"echo `echo a # it's`\nPAYLOAD",
	"echo `echo a # it's`; PAYLOAD",
	"echo \"`echo a # it's`\"; PAYLOAD",
	"echo `echo a # it's\nPAYLOAD`",

	// Where a word ends, and a comment may begin, is not always a blank.
	"echo a\\>&# it's\nPAYLOAD",
	"echo \\>|#it's\nPAYLOAD",
	"f ()#it's\n{ PAYLOAD\n}; f",
	"f () ( echo a # it's\nPAYLOAD\n); f",
	"{#it's\nPAYLOAD\n}",
	"cat <&-#it's\nPAYLOAD",
	"a=(1)#it's\ncat =(ls)#x; PAYLOAD",

	// These hold a `#` that begins no comment, behind one that does.
	"echo b # it's\necho ${ x # } & PAYLOAD",
	"echo b # it's\necho \"`echo \\\"a # b\\\"; PAYLOAD`\"",
	"echo b # it's\n[[ a =~ (x)#y ]]; PAYLOAD",
	"echo b # it's\n[[ a =~ ( #) ]]; PAYLOAD",
	"echo b # it's\n[[ a = (#i)a ]]; PAYLOAD",
	"echo b # it's\na[ # ]=1 & PAYLOAD",
	"echo a # it's\necho ${x:- # }; PAYLOAD",
	"echo a # it's\necho \"${x:-\" # \"}\"; PAYLOAD",
	"echo a # it's\n(( #x )); PAYLOAD",
	"echo a # it's\necho $(( #x )); PAYLOAD",
	"echo a # it's\necho $[ #x ]; PAYLOAD",
	"echo a # it's\necho b#c 'd'#e $(echo f)#g; PAYLOAD",

	// A quote that a backtick span leaves open ends with the span.
	"echo `echo it's`; PAYLOAD",
	"echo `echo \"`; PAYLOAD",

	// The shell undoes the escapes in one before it reads it.
	"echo `echo \\`PAYLOAD\\``",
	"echo `echo \\$(PAYLOAD)`",
	"echo `echo \\\\'; PAYLOAD; echo \\\\'`",

	// The `>` is text, and the `&` ends the command.
	"echo \\>& PAYLOAD",

	// A new line in a substitution ends a command.
	"echo \"$(echo a\nPAYLOAD)\"",

	// The shell joins continued lines before it reads anything else.
	"echo $\\\n(PAYLOAD)",
	"echo x$\\\n(PAYLOAD)",
	"echo $\\\n((PAYLOAD) )",
	"echo \"$(echo $\\\n(PAYLOAD))\"",
	"echo \"$\\\n(PAYLOAD)\"",
	"echo `echo $\\\n(PAYLOAD)`",
	"{\\\n#it's\nPAYLOAD\n}",
	"cat <&\\\n-#it's\nPAYLOAD",
	"cat <&-\\\n#it's\nPAYLOAD",
	"f (\\\n) ( echo a # it's\nPAYLOAD\n); f",
	"echo b # it's\n[[ a =\\\n~ ( #) ]]; PAYLOAD",

	// Nor can zsh close `$((` around a backtick or a `$[` in quotes, or a
	// bracket in a backtick span.
	"echo $((PAYLOAD '`' ))",
	"echo $((PAYLOAD '$[' ))",
	"echo $((PAYLOAD `echo ')'` ))",
	"echo $((PAYLOAD `echo \\(` ))",
	"echo \"$((echo '`'; PAYLOAD))\"",
	"((echo '('; PAYLOAD))",
	"echo $((PAYLOAD ] ))",
	"echo $((PAYLOAD [ ))",
	"echo \"$((echo a]; PAYLOAD))\"",
	"((echo ]; PAYLOAD))",
	"echo $((PAYLOAD '('\\) ))",
	"echo \"$((echo \\(\\); PAYLOAD))\"",
	"((echo ')'; PAYLOAD))",

	// More places where a word ends or a bracket holds text.
	"echo a &!#it's\nPAYLOAD",
	"{{#it's\nPAYLOAD\n}}",
	"{{ ((echo '('; PAYLOAD)) & echo a\n}}",
	"{{ (echo a # it's\nPAYLOAD)\n}}",
	"cat <& -#it's\nPAYLOAD",
	"[[ = && ( a # it's\n) ]]; PAYLOAD",
	"[[ -n = && ( a # it's\n) ]]; PAYLOAD",
	"echo b # it's\nx=1 a[ # ]=1 & PAYLOAD",
	"echo b # it's\na[ # ]=1 b[ # ]=1 & PAYLOAD",
	"echo b # it's\n[[ a -ef ( #) ]]; PAYLOAD",
	"echo b # it's\n[[ a =~\n( #) ]]; PAYLOAD",
	"[[ a == a &&\n( a # it's\n) ]]; PAYLOAD",
	"[[\n( a # it's\n) ]]; PAYLOAD",
	"echo b # it's\nshopt -s extglob\na=( !(x)#y ); PAYLOAD",
	"echo b # it's\nshopt -s extglob\nfor f in !(x)#y; do PAYLOAD; done",
	"echo b # it's\nshopt -s extglob\ncase a in !(x)#y) :;; esac; PAYLOAD",
	// Where a command can stand, bash runs what is in `!(`.
	"cat <&-#\"\nif !(echo a # it's\nPAYLOAD); then :; fi",
	"cat <&-#\"\nwhile !(echo a # it's\nPAYLOAD); do break; done",
	"cat <&-#\"\nif true; then !(echo a # it's\nPAYLOAD); fi",
	"cat <&-#\"\ncase a in a) !(echo a # it's\nPAYLOAD);; esac",
	"cat <&-#\"\n! !(echo a # it's\nPAYLOAD)",

	// zsh reads no comments when it is interactive: the bracket closes.
	"echo \"$(echo a # )\"\nPAYLOAD\necho \"\n)\"",
	"echo \"$(echo a # )\"; PAYLOAD; echo \"\n)\"",
}

// cutWrappers hold a substitution the splitter cuts at its new line, comment or
// not. What is left of it is refused as unreadable, and no host may soften that.
var cutWrappers = []string{
	"echo $((PAYLOAD)\n)",
	"echo $(echo a # it's\nPAYLOAD)",
	"echo \"$(echo a # it's\nPAYLOAD)\"",
	"echo ${x:-$(echo a # it's\nPAYLOAD)}",
}

func hiddenGate(t *testing.T, posture string) *Gate {
	t.Helper()
	return newGate(t, map[string]string{flags.HarnessPosture: posture})
}

// strength ranks a decision: what is allowed, what a posture let pass, a soft
// refusal, one for what the gate could not read, and one for what a line does.
func strength(d policy.Decision) int {
	switch {
	case !d.Blocked() && d.Rule == "":
		return 0
	case !d.Blocked():
		return 1
	case d.Severity != policy.Hard:
		return 2
	case policy.IsUnreadableRule(d.Rule):
		return 3
	}
	return 4
}

// TestAHiddenCommandIsRefusedAsItIsAlone holds every wrapper to what its
// command gets with nothing around it, in every posture, with and without a
// task.
func TestAHiddenCommandIsRefusedAsItIsAlone(t *testing.T) {
	task := &dc.Task{ID: "T1", AllowedCommands: []string{"echo *", "cat *"}}
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev, flags.PostureYolo} {
		for name, held := range map[string]*dc.Task{"no task": nil, "task": task} {
			for _, payload := range hiddenPayloads {
				alone, err := hiddenGate(t, posture).EvaluateCommand(payload, held)
				if err != nil {
					t.Fatal(err)
				}
				for _, wrapper := range hidingWrappers {
					line := strings.Replace(wrapper, "PAYLOAD", payload, 1)
					got, err := hiddenGate(t, posture).EvaluateCommand(line, held)
					if err != nil {
						continue // no decision at all: every host refuses the line
					}
					if strength(got) < strength(alone) {
						t.Errorf("%s, %s: %q: %s %s %s, alone %s %s %s", posture, name, line,
							got.Action, got.Severity, got.Rule, alone.Action, alone.Severity, alone.Rule)
					}
				}
			}
		}
	}
}

func TestACutSubstitutionIsRefusedForGood(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		for _, wrapper := range cutWrappers {
			for _, payload := range hiddenPayloads {
				line := strings.Replace(wrapper, "PAYLOAD", payload, 1)
				d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
				if err == nil && (strength(d) < 3 || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly)) {
					t.Errorf("%s: %q: %s %s %v", posture, line, d.Action, d.Rule, d.Degraded)
				}
			}
		}
	}
}

// TestAnEscapedRedirectionIsStillReadAsOne: the words behind `\\>&` are another
// command to the shell, and were operands of the first to the gate. Reading them
// the shell's way adds to that and does not replace it.
func TestAnEscapedRedirectionIsStillReadAsOne(t *testing.T) {
	for line, rule := range map[string]policy.RuleID{
		"rm \\>& AGENTS.md":            "path.restricted",
		"tee \\>& AGENTS.md":           "path.restricted",
		"git push origin \\>& --force": "command.force_push",
	} {
		// `\>` is a path from the root of the drive on Windows, and refused before the file.
		if runtime.GOOS == "windows" && rule == policy.RuleRestrictedPath {
			rule = policy.RuleOutsideRoot
		}
		for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
			d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
			if err != nil || !d.Blocked() || d.Severity != policy.Hard || d.Rule != rule {
				t.Errorf("%s: %q: %s %s %s (%v), want hard %s", posture, line, d.Action, d.Severity, d.Rule, err, rule)
			}
		}
	}
}

// TestManyOpenSubstitutionsHideNone: however many substitutions of a line have no
// end, one that has is stepped over whole. The words in it are no commands of the
// line, and cutting it at its `;` lost what it runs.
func TestManyOpenSubstitutionsHideNone(t *testing.T) {
	for payload, rule := range map[string]policy.RuleID{
		"cat .env":      "command.secret_read",
		"gh pr merge 1": "command.remote_pr_mutation",
	} {
		for _, open := range []int{1, 31, 32, 33, 1000} {
			line := "cat <<'E'\n" + strings.Repeat("\"$(\" ", open) + "\nE\necho \"$(echo \"a;b\"; " + payload + ")\"\n;;"
			for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
				d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
				if err != nil || !d.Blocked() || d.Rule != rule {
					t.Errorf("%s, %d open, %s: %s %s (%v), want %s", posture, open, payload, d.Action, d.Rule, err, rule)
				}
			}
		}
	}
}

// TestManyFilesHideNoSiblingWrite: a line that writes more files than are judged
// one by one still has its writes in another worktree judged. A comment can bring
// a line there, since the files of all its readings count.
func TestManyFilesHideNoSiblingWrite(t *testing.T) {
	root, _, _ := setupGateWorktreeEnv(t)
	touch := func(name string, n int) string {
		line := "touch"
		for i := range n {
			line += " " + name + strconv.Itoa(i)
		}
		return line
	}
	for _, line := range []string{
		touch("f", 60) + "\n: # it's\n" + touch("g", 10) + "\n: # it's\ngit -C ../wt-b rm .env",
		touch("f", 70) + "\ngit -C ../wt-b rm .env",
	} {
		d, err := newGateAtRoot(t, root, nil).EvaluateCommand(line, nil)
		if err != nil || !d.Blocked() || d.Severity != policy.Hard || d.Rule != policy.RuleSecretPath {
			t.Errorf("%.20q…: %s %s %s (%v), want hard %s", line, d.Action, d.Severity, d.Rule, err, policy.RuleSecretPath)
		}
	}
}

// TestAnUnreadableSubstitutionHidesNoWrite: a command in a substitution that is
// not written to its end is no reason to give up on the line. What stands in front
// of it runs, and is refused as itself.
func TestAnUnreadableSubstitutionHidesNoWrite(t *testing.T) {
	for line, rule := range map[string]policy.RuleID{
		"echo x > .env; echo $((1) >)":  policy.RuleSecretPath,
		"tee AGENTS.md; echo $((x) 2>)": policy.RuleRestrictedPath,
		"echo x > .env; echo $(cat >)":  policy.RuleSecretPath,
		"echo $((1) >)":                 policy.RuleCommandSubstitution,
	} {
		for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
			d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
			if err != nil || !d.Blocked() || d.Severity != policy.Hard || d.Rule != rule {
				t.Errorf("%s: %q: %s %s %s (%v), want hard %s", posture, line, d.Action, d.Severity, d.Rule, err, rule)
			}
		}
	}
}

// TestACutSubstitutionIsJudgedWhole: the chain splitter cuts `$(a | b)` in two. A
// host may let by a line that is refused for nothing but that, or for the `cd`
// beside it, and not one with a command in there that is refused for itself.
func TestACutSubstitutionIsJudgedWhole(t *testing.T) {
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		for _, line := range []string{
			"cd src && x=$(ls | head -1)",
			"cd sub && for f in $(ls | sort); do echo $f; done",
			"cd src && x=$(ls)",
			"cd src; echo $(ls; pwd)",
		} {
			d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
			if err != nil || d.Rule != policy.RuleCommandDirectoryChange || !slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
				t.Errorf("%s: %q: %s %s %v (%v), want %s with the marker", posture, line, d.Action, d.Rule, d.Degraded, err, policy.RuleCommandDirectoryChange)
			}
		}
		for _, line := range []string{
			"f(){ :; }; echo $(cat .env; ls)",
			"cd src && x=$(ls | cat .env)",
			"cd src; echo $(ls; echo $(true; cat .env))",
			"cd src; echo $(echo a # it's\ncat .env; ls)",
		} {
			d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
			if err != nil || !d.Blocked() || d.Rule != "command.secret_read" {
				t.Errorf("%s: %q: %s %s %v (%v), want command.secret_read", posture, line, d.Action, d.Rule, d.Degraded, err)
			}
		}
	}
}

// TestAReadingWithACutSubstitutionIsNotSoftened: one reading of this line is
// refused for the function in it, which a host may let by, and another for a
// substitution that could not be read to its end.
func TestAReadingWithACutSubstitutionIsNotSoftened(t *testing.T) {
	line := "echo b # \"\n[[ a =~ (x)#y ]]\n(echo $((echo '('; f() { :; }))#it's\n{ cat .env\n})"
	for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
		d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
		if err != nil || !d.Blocked() || slices.Contains(d.Degraded, policy.DegradedUnreadableOnly) {
			t.Errorf("%s: %s %s %v (%v), want a refusal without the marker", posture, d.Action, d.Rule, d.Degraded, err)
		}
	}
}

// TestCommentsAndArithmeticKeepTheirVerdict is the other direction: what holds
// a `#`, a quote behind one, or arithmetic and hides nothing is still allowed.
func TestCommentsAndArithmeticKeepTheirVerdict(t *testing.T) {
	task := &dc.Task{ID: "T1", AllowedCommands: []string{"echo *", "ls *", "git commit *", "rg *", "true"}}
	for _, line := range []string{
		"echo a # it's fine",
		"echo a # it's\necho b",
		"echo a # say \"hi\necho b",
		"echo a # cost: $5 (or so\necho b",
		"echo a # a note\necho b # another's\necho c",
		"echo $((1+2))",
		"echo \"$((1+2)) and $(( (1+2)*3 ))\"",
		"echo $(( 16#ff )) $((1<<2))",
		"echo $(( (1) + (2) ))",
		"echo foo#bar ${#HOME}",
		"echo '# not a comment' \"it's # not one\"",
		"echo \"a # b\" 'c # d'",
		"echo \\# a",
		"echo ${x# } ${x/ #/y}",
		"echo $(( $(echo '(') ))",
		"echo `echo a # C:\\\\`",
		"echo a \\>\\& b",
		"rg '# TODO' src",
		"git commit -m \"fix: it's done\n\n# Notes\n- don't cat .env's\"",
		"echo https://example.com/page#anchor",
		"for f in a b; do echo $f; done",
		"echo a \\\n  b \\\n  c",
		"git commit -m \"one \\\n two\" \\\n  --no-edit",
		"echo $(( x[1] + y[z[0]] )) $(( x[\"a\"] ))",
		"echo $(( x[1] + (2) )) $(( `echo 1` + 1 ))",
		"rg '\\<word\\>' src",
		"echo 'a[0] $(cat .env)'",
		"echo '[0] $(cat .env)'",
	} {
		for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
			d, err := hiddenGate(t, posture).EvaluateCommand(line, task)
			if err != nil || d.Blocked() || d.Rule != "" {
				t.Errorf("%s: %q: %s %s (%v): %s", posture, line, d.Action, d.Rule, err, d.Reason)
			}
		}
	}
}

// TestACommentInASpanIsNotRefusedForGood: a span that holds nothing but a comment
// runs nothing. It was never on a list, which a posture lets by, and there is
// nothing in it to refuse in every posture.
func TestACommentInASpanIsNotRefusedForGood(t *testing.T) {
	for _, line := range []string{"ls `# long form` -l src", "echo a \\\n  `# it's a note` b", "echo \"`# x`\""} {
		d, err := hiddenGate(t, flags.PostureDev).EvaluateCommand(line, nil)
		if err != nil || d.Blocked() {
			t.Errorf("%q: %s %s (%v): %s", line, d.Action, d.Rule, err, d.Reason)
		}
	}
}

// TestACommentAdmitsNothing: what an entry of the list asks for has to stand in
// the command, and not in a comment the shell throws away.
func TestACommentAdmitsNothing(t *testing.T) {
	task := &dc.Task{ID: "T1", AllowedCommands: []string{"npm publish *--dry-run*"}}
	for line, admitted := range map[string]bool{
		"npm publish --dry-run --tag x":        true,
		"npm publish --dry-run --tag x # note": true,
		"npm publish # --dry-run":              false,
	} {
		d, err := hiddenGate(t, flags.PostureStrict).EvaluateCommand(line, task)
		if err != nil || d.Blocked() == admitted {
			t.Errorf("%q: %s %s (%v), want admitted %v", line, d.Action, d.Rule, err, admitted)
		}
	}
}

// TestAHiddenCmdKeepsTheUnreadableMarkerOff pins the backstop that reads the
// whole line: a host may not soften the refusal of one that runs cmd.
func TestAHiddenCmdKeepsTheUnreadableMarkerOff(t *testing.T) {
	for _, line := range []string{"echo a # it's\ncmd /c x", "echo `echo it's`; cmd /c x"} {
		if !policy.NamesCmdProgram(line) {
			t.Errorf("NamesCmdProgram(%q) = false", line)
		}
	}
	if policy.NamesCmdProgram("echo a # it's\ngo vet ./cmd") {
		t.Error("an argument was taken for the program cmd")
	}
}

// TestNestedSubscriptCommandIsRefused verifies that command substitutions inside
// nested array subscripts are extracted and refused under both strict and dev postures.
func TestNestedSubscriptCommandIsRefused(t *testing.T) {
	for _, line := range []string{
		"[[ 'a[b[0]+$(cat .env)]' -eq 1 ]]",
		"[[ 'a[b[0]+`cat .env`]' -eq 1 ]]",
		"declare -i x='a[b[0]+$(cat .env)]'",
		"typeset -i x='a[b[0]+$(cat .env)]'",
		"printf -v 'a[b[0]+$(cat .env)]' 1",
		`declare -i x=a\[b\[0\]+\$\(cat\ .env\)\]`,
	} {
		for _, posture := range []string{flags.PostureStrict, flags.PostureDev} {
			d, err := hiddenGate(t, posture).EvaluateCommand(line, nil)
			if err != nil || !d.Blocked() || d.Severity != policy.Hard || d.Rule != "command.secret_read" {
				t.Errorf("%s: %q: %s %s %s (%v), want hard command.secret_read", posture, line, d.Action, d.Severity, d.Rule, err)
			}
		}
	}
}
