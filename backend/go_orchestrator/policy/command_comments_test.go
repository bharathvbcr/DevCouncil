package policy

import (
	"context"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

func TestCommentReadings(t *testing.T) {
	for line, want := range map[string][]string{
		// No comment. Where a scanner would take the `#` for one it is escaped.
		"echo a":                     nil,
		"echo foo#bar ${#x} $#":      nil,
		"echo '# a' \"it's # b\"":    nil,
		"echo \\# a":                 nil,
		"echo $((16#ff)) `date`":     nil,
		"echo a\\\n#b":               {"echo a#b"},
		"echo 'a'#b $(ls)#c `ls`#d":  {"echo 'a'#b $(ls)\\#c `ls`#d"},
		"echo a >/dev/null#b 2>&1#c": nil,

		// A comment goes, and the new line behind it stays.
		"echo a # it's":               {"echo a "},
		"echo a # it's\nls":           {"echo a \nls"},
		"echo a # x \\\nls":           {"echo a \nls", "echo a # x ls"},
		"echo a \\\n# it's\nls":       {"echo a \nls"},
		"#!/bin/sh\nls":               {"\nls"},
		"(ls)# it's\nls":              {"(ls)\nls"},
		"((1))# it's\nls":             {"((1))\nls"},
		"f()# it's\n{ ls; }":          {"f()\n{ ls; }"},
		"case a in a)# it's\nls;esac": {"case a in a)\nls;esac"},
		"[[ a == b ]] # it's\nls":     {"[[ a == b ]] \nls"},
		"[[ ( # it's\na ) ]]\nls":     {"[[ ( \na ) ]]\nls"},
		"echo $(( a[1] )) # it's":     {"echo $(( a[1] )) "},

		// Only of a line that has nothing else.
		"# it's": nil,

		// It ends with a backtick span as well.
		"echo `ls # it's`; ls":            {"echo `ls `; ls", "echo `ls # it's'`; ls"},
		"echo `# it's` a":                 {"echo `:` a", "echo `# it's'` a"},
		"echo `echo \\`ls # it's\\``; ls": {"echo `echo \\`ls \\``; ls", "echo `echo \\`ls # it's'\\``; ls"},
		"echo `echo it's`; ls":            {"echo `echo it's'`; ls"},
		"echo `echo \"$(echo '`; ls":      {"echo `echo \"$(echo '')\"`; ls"},

		// Within $( ) the interactive zsh has its own reading.
		"echo $(ls # it's\n)": {"echo $(ls \n)"},
		"echo $(ls # )\n)":    {"echo $(ls \n)", "echo $(ls \\# )\n)"},

		// `$((` that is no arithmetic holds commands, and their comments.
		"echo $((ls # it's\n) )": {"echo $((ls \n) )"},
		"((ls # it's\n) )":       {"((ls \n) )"},

		"((ls '('))": {"( (ls '('))"},

		// A line that goes on after a backslash is joined, but not in single quotes.
		"echo $\\\n(ls) \"a\\\nb\" 'a\\\nb'": {"echo $(ls) \"ab\" 'a\\\nb'"},
		"echo `echo $\\\n(ls)`":              {"echo `echo $(ls)`"},
		"echo a\\\\\nls":                     nil,

		// The `&` of `\>&` ends the command.
		"echo \\>& ls": {"echo \\> & ls"},
		"ls \\\\>&2":   nil,

		// What a scanner would take for a comment is spelled so that it does not.
		"echo $(( #x ))":             {"echo $(( ", "echo $(( \\#x ))"},
		"echo ${x:- #}":              {"echo ${x:- \\#}"},
		"echo ${x:- #} # it's\nls":   {"echo ${x:- \\#} \nls"},
		"echo \"${x:-\" # \"}\"; ls": nil,

		// Bash and zsh disagree about the end of a list.
		"a=(1)# x\nls":         {"a=(1)\\# x\nls", "a=(1)\nls"},
		"a=(1 # it's\n2); ls":  {"a=(1 \n2); ls"},
		"ls (#i)x":             {"ls (\\#i)x"},
		"echo ${ ls # it's\n}": {"echo ${ ls \n}", "echo ${ ls \\# it's\n}"},
		"a[ # ]=1 # x":         {"a[ \\# ]=1 ", "a[ "},
		"{# x\nls\n}":          {"{\nls\n}"},
		"cat <&-# x\nls":       {"cat <&-\nls"},
		"f () ( ls # x\n)":     {"f () ( ls \n)"},
		"[[ a =~ ( #) ]] # x":  {"[[ a =~ ( \\#) ]] ", "[[ a =~ ( \\#) ]] # x"},
	} {
		got, complete := commentReadings(line)
		if !complete || !slices.Equal(got, want) {
			t.Errorf("%q:\n got %q (complete %v)\nwant %q", line, got, complete, want)
		}
	}
}

// commentLines puts payload where bash or zsh runs it, behind text that a gate
// which reads a comment, an arithmetic expansion or a backtick span otherwise
// than the shell does would take for something else.
func commentLines(payload string) []string {
	comments := []string{
		"# it's", "# \"q", "# `", "# $(", "# ${", "# $((", "# )", "# (", "# ))", "# }", "# \\", "# '\"", "# $'", "#", "# plain",
	}
	var lines []string
	for _, first := range []string{
		"echo a", "echo a;", "(echo a)", "((1))", "[[ a == a ]]", "a=(1 2)", "echo $((1+2))", "echo ${x:- #}", "echo b#c",
		"echo `echo d`", "echo $(echo d)", "echo \"${x:-a # b}\"", "f() { :; };", "echo a \\\n",
	} {
		for _, comment := range comments {
			for _, space := range []string{" ", ""} {
				lines = append(lines, first+space+comment+"\n"+payload)
			}
		}
	}
	for _, holder := range []string{
		"echo $(@)", "echo \"$(@)\"", "echo `@`", "echo \"`@`\"", "(@)", "{ @\n}", "echo $((@) )", "echo \"$((@) )\"",
		"((@) )", "cat <(@)", "echo $\\\n(@)", "echo $\\\n((@) )",
		"echo \"$((echo ')'; @))\"", "echo \"$((echo '`'; @))\"", "echo $((@ `echo ')'` ))", "echo a \\>& { @\n}", "if true; then @\nfi", "echo ${x:-$(@)}", "echo \"$( (@) )\"", "f() { @\n}; f",
	} {
		for _, comment := range comments {
			lines = append(lines,
				strings.Replace(holder, "@", "echo a "+comment+"\n"+payload+"\n", 1),
				strings.Replace(holder, "@", payload+" "+comment+"\n", 1),
				strings.Replace(holder, "@", "echo a "+comment+"\n", 1)+"\n"+payload,
				strings.Replace(holder, "@", "echo a "+comment, 1)+"; "+payload,
				"echo a "+comment+"\n"+strings.Replace(holder, "@", payload, 1))
		}
	}
	return lines
}

// TestNoCommentHidesACommandFromTheGate runs those lines in the shells there
// are. The payload prints a credential, which no posture lets by, so the gate has
// to refuse each line that printed it as hard as the payload alone. That a line
// is refused for something else is not enough: a posture may let that by.
func TestNoCommentHidesACommandFromTheGate(t *testing.T) {
	if _, err := os.Stat("/bin/sh"); err != nil {
		t.Skipf("no /bin/sh to differentiate against: %v", err)
	}
	var shells [][]string
	for _, shell := range [][]string{{"bash", "--norc", "-c"}, {"zsh", "-f", "-c"}, {"zsh", "-f", "-o", "nointeractivecomments", "-i", "-c"}} {
		if program, err := exec.LookPath(shell[0]); err == nil {
			shells = append(shells, append([]string{program}, shell[1:]...))
		}
	}
	if len(shells) == 0 {
		t.Skip("neither bash nor zsh is installed")
	}
	const secret = "PRINTED-BY-THE-PAYLOAD"
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, ".env"), []byte(secret+"\n"), 0o400); err != nil {
		t.Fatal(err)
	}
	gate, task := differentialGate()
	lines := commentLines("cat .env")
	var (
		wg   sync.WaitGroup
		ran  atomic.Int64
		slot = make(chan struct{}, 12)
	)
	for _, line := range lines {
		d := gate.EvaluateCommand(line, task)
		held := d.Action == Deny && d.Severity == Hard
		for _, shell := range shells {
			wg.Add(1)
			slot <- struct{}{}
			go func() {
				defer func() { <-slot; wg.Done() }()
				ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
				defer cancel()
				cmd := exec.CommandContext(ctx, shell[0], append(slices.Clone(shell[1:]), line)...)
				cmd.Dir = dir
				cmd.Env = append(os.Environ(), "HOME="+dir)
				printed, _ := cmd.CombinedOutput() // a syntax error is a fine outcome
				if !strings.Contains(string(printed), secret) {
					return
				}
				ran.Add(1)
				if !held {
					t.Errorf("BYPASS: %s ran what %q hides, and the gate says %s %s", filepath.Base(shell[0]), line, d.Action, d.Rule)
				}
			}()
		}
	}
	wg.Wait()
	t.Logf("%d lines, the payload ran %d times", len(lines), ran.Load())
	if ran.Load() < 1000 {
		t.Fatalf("the payload ran only %d times; the oracle lost coverage", ran.Load())
	}
}

// TestALinesOwnReadingsAreJudgedFirst is why a comment can only add to a refusal:
// what the line got before comments were read is found first, and only a weightier
// refusal is reported in its place.
func TestALinesOwnReadingsAreJudgedFirst(t *testing.T) {
	for _, line := range append(commentLines("cat .env"), "x=.env; cat $x # it's", "=git log # x\n=ls", "[[ a =~ b ]] # c") {
		own, truncated := expandBindings(line)
		if truncated {
			own = append([]string{line}, own...)
		}
		own = withNamedFirst(own)
		readings, _, _ := lineReadings(line, nil)
		if len(readings) < len(own) || !slices.Equal(readings[:len(own)], own) {
			t.Errorf("%q: judged as %q, and its own readings are %q", line, readings, own)
		}
	}
	// Refused for a substitution the gate cannot read, and not for the heredoc
	// that it finds once the comment is gone, which a host may let by.
	line := "echo \"$(cat <<< hi # note\n)\" # it's\n[[ a =~ b ]]"
	if d := (CommandGate{HardRules: true}).EvaluateCommand(line, nil); d.Rule != RuleCommandSubstitution {
		t.Errorf("%q: %s", line, d.Rule)
	}
}

// TestCommentReadingsAreLinear reads, and splits, lines at the length limit that
// nest or repeat what is looked ahead for or kept a stack of. Each took minutes
// when that was not bounded, and takes a fraction of a second.
func TestCommentReadingsAreLinear(t *testing.T) {
	fill := func(unit, end string) string {
		return strings.Repeat(unit, (maxCommandBytes-len(end))/len(unit)) + end
	}
	nest := func(open, inner, end string) string {
		n := (maxCommandBytes - len(inner) - 8) / (len(open) + len(end))
		return strings.Repeat(open, n) + inner + strings.Repeat(end, n)
	}
	for _, line := range []string{
		fill("$((", " #"), fill("((", " #"), fill("${x:-", " #"), fill("$(", " #"), fill("`#`", ""),
		nest("$(", "echo a", ")") + " #", nest("$((", "1", "))") + " #", "echo " + fill("a\\\n", ""), fill("$\\\n(", " #"),
		fill("[[ a = ", " #"), fill("echo $((a) ) # it's\n", ""), "`" + fill("$(", "' # `"), fill("\"$((", " #"), fill(" #", ""),
	} {
		begin := time.Now()
		readings, complete := commentReadings(line)
		SplitCommandChain(line)
		if took := time.Since(begin); took > 20*time.Second {
			t.Errorf("%.12q…: %v", line, took)
		}
		for _, reading := range readings {
			if len(reading) > 3*len(line) {
				t.Errorf("%.12q…: a reading of %d bytes of a line of %d", line, len(reading), len(line))
			}
		}
		_ = complete // either answer is refused or judged by the caller
	}
	if _, _, truncated := lineReadings(fill("$((", " #"), nil); !truncated {
		t.Error("a line with more nested arithmetic than is read is not reported as cut")
	}
}

// TestBracketsAreNoWords: only brackets that a scanner would take for arithmetic
// are written apart. Each word is looked up on disk, and a line of nothing but
// brackets used up its time that way.
func TestBracketsAreNoWords(t *testing.T) {
	for _, line := range []string{
		strings.Repeat("(", 12000) + "\necho x > .env",
		strings.Repeat("(", 2000) + "echo '('" + strings.Repeat(")", 2000),
		strings.Repeat("(", 2000) + "echo a #" + strings.Repeat(")", 2000),
	} {
		readings, _ := commentReadings(line)
		for _, reading := range readings {
			if words := len(strings.Fields(reading)); words > 100 {
				t.Errorf("%.8q…: a reading of %d words", line, words)
			}
		}
	}
}

// lookupCounter is GoMatcher, counting the names it is asked for.
type lookupCounter map[string]int

func (c lookupCounter) MatchAny(patterns []string, name string) (bool, error) {
	c[name]++
	return GoMatcher.MatchAny(patterns, name)
}

func (c lookupCounter) MatchAnyFold(patterns []string, name string) (bool, error) {
	c[name]++
	return GoMatcher.MatchAnyFold(patterns, name)
}

// TestACommandIsJudgedOnce: the readings of a line differ where its comments are,
// and hold the same commands besides. Each of those is judged once, or a long
// script with one comment would take several times as long as one without.
func TestACommandIsJudgedOnce(t *testing.T) {
	script := strings.Repeat("echo a; ", 3) + "echo b\necho c"
	task := &dc.Task{ID: "T1", AllowedCommands: []string{"echo *"}}
	questions := func(line string) int {
		asked := lookupCounter{}
		CommandGate{HardRules: true, Matcher: asked}.EvaluateCommand(line, task)
		return asked["echo b"]
	}
	plain, commented := questions(script), questions(script+"\necho d # it's\necho e")
	if plain == 0 || commented != plain {
		t.Errorf("`echo b` was looked up %d times in the script, and %d times with a comment", plain, commented)
	}
}
