package policy

import (
	"fmt"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"

	"mvdan.cc/sh/v3/syntax"
)

func TestParseLineAsWritesEachCommandOnALineOfItsOwn(t *testing.T) {
	for line, want := range map[string][]string{
		`cat f; echo "a b" 'c;d' > g`: {"cat f\necho \"a b\" 'c;d' >g"},
		`echo "$(cat f)" $(ls)`:       {"echo \"$(:)\" $(:)\ncat f\nls"},
		"echo `echo \\`cat f\\``":     {"echo $(:)\necho $(:)\ncat f"},
		"echo a # it's\ncat f":        {"echo a\ncat f"},
		`f() { cat f; }; f`:           {"cat f\nf"},
		`{ ls; } > f`:                 {": >f\nls"},
		`for x in a b; do cat $x; done`: {
			"x=a\nx=b\ncat $x"},
		`x=a export Y=b; cat ${x:-"it's"}`:      {"x=a\nY=b\nx=a export Y=b\ncat ${x:-}"},
		"cat <<E\n$(ls) it's\nE\ncat f":         {"cat\nls\ncat f"},
		`cat <(ls) $((1 + $(id)))`:              {"cat <(:) $((0))\nls\nid"},
		`a=(b "c d"); a[1]=e`:                   {"a=(b \"c d\")\na[0]=e"},
		`echo a\ b \$x`:                         {`echo a\ b \$x`},
		"ca\\\nt f":                             {"cat f"},
		`echo ''`:                               {`echo ''`},
		"ls !(a|'b'); cat f":                    {"ls !(a|'b')\ncat f"},
		"echo a <o\\":                           {`echo a <o\\`},
		"echo ${x:'$(cat f)'}":                  {"echo ${x:-}\ncat f"},
		"[[ 'a[$(cat f)]' -eq 1 ]]":             {"cat f"},
		"[[ 'a[b[0]+$(cat f)]' -eq 1 ]]":        {"cat f"},
		"[[ 'a[b[0]+`cat f`]' -eq 1 ]]":         {"cat f"},
		"[[ 'a[b[c[0]]+$(cat f)]' -eq 1 ]]":     {"cat f"},
		"[[ 'a[0]+b[c[1]+$(cat f)]' -eq 1 ]]":   {"cat f"},
		`declare -i x=a\[b\[0\]+\$\(cat\ f\)\]`: {"x=a\\[b\\[0\\]+\\$\\(cat\\ f\\)\\]\ndeclare -i x=a\\[b\\[0\\]+\\$\\(cat\\ f\\)\\]\ncat f"},
		"echo 'a[0] $(cat f)'":                  {"echo 'a[0] $(cat f)'"},
		"echo '[0] $(cat f)'":                   {"echo '[0] $(cat f)'"},
	} {
		read, err := parseLineAs(line, syntax.LangBash, 0, nil)
		var all []string
		for _, c := range read.commands {
			all = append(all, c.text)
		}
		got := []string{strings.Join(all, "\n")}
		if err != nil || !slices.Equal(got, want) {
			t.Errorf("parseLineAs(%q) = %q, %v; want %q", line, got, err, want)
		}
	}
}

// Each command is a reading of its own, behind the values it refers to.
func TestParseLineGivesEachCommandItsValues(t *testing.T) {
	for line, want := range map[string][]string{
		"cat f;":                               {"cat f"},
		"x=a; y=$x; z=b; ls; f() { cat $y; }":  {"ls", "x=a\ny=$x\ncat $y"},
		"x=a; if x=b; then cat $x; fi":         {"x=a\nx=b\ncat $x"},
		"for x in a b; do cat $x; ls; done":    {"x=a\nx=b\ncat $x", "ls"},
		"x=a; echo \"$(x=b; cat $x)\"":         {"echo \"$(:)\"", "x=a\nx=b\ncat $x"},
		"echo 2>&1 \"$(cat f;)\" <o\\":         {"echo \"$(:)\" 2>&1 <o\\\\", "cat f"},
		"x=a; x=*(e:'ls':); cat $x":            {"x=a\nx=*(e:'ls':)\ncat $x", "x=a\ncat $x"},
		"x=a >o; export y=$x; z=$y cat $y":     {": >o", "x=a\nexport y=$x", "x=a\ny=$x\nz=$y cat $y"},
		"while read l; do ls; done < <(cat f)": {": < <(:)", "cat f"},
		"ls 2> >(cat f)":                       {"ls 2> >(:)", "cat f"},
		"x=a; export \"x=b c\"; cat $x":        {"x=a\nx=\"b c\"\ncat $x"},
		"echo \"${x:-'$(cat f)'}\"":            {"cat f"},
		"for (('$(cat f)';0;)); do :; done":    {"cat f"},
		"declare x=a; cat $x":                  {"x=a\ncat $x"},
		"x=a ls; x=b; cat $x":                  {"x=a ls", "x=b\ncat $x"},
		"f() { cat $x; }; x=a f":               {"x=a\ncat $x"},
		"echo $((cat f) )":                     {"echo $(:)", "cat f"},
		"((cat f); ls)":                        {"cat f", "ls"},
		"x=$x; cat $x":                         {"x=$x\ncat $x"},
		"cat f\necho )":                        {"cat f"},
		"echo $'\\'\ncat f\n'":                 {"echo $'\\'\ncat f\n'", "echo $'\\'", "cat f"},
		"x=a; echo ${x:s/b/$'$(cat f)'/} $~x":  {"x=a\necho ${x:-} ${x}", "cat f"},
	} {
		var got []string
		for _, c := range parseLine(line, nil).commands {
			got = append(got, c.text)
		}
		for _, text := range want {
			if !slices.Contains(got, text) {
				t.Errorf("parseLine(%q) = %q; want %q among them", line, got, text)
			}
		}
	}
}

// Every command may refer to every assignment, and the text made of that is bounded.
func TestParseLineIsBounded(t *testing.T) {
	var chain, wide strings.Builder
	chain.WriteString("x0=a")
	for i := 1; i < 6000; i++ {
		fmt.Fprintf(&chain, ";x%d=$x%d", i, i-1)
	}
	chain.WriteString("; f() { ls $x5999; }")
	start := time.Now()
	if p := parseLine(chain.String(), nil); p.unread != nil || !slices.ContainsFunc(p.commands, func(c parsedText) bool { return strings.HasPrefix(c.text, "x0=a\n") }) {
		t.Errorf("a chain of values = %d commands, %v; want the last with all of them", len(p.commands), p.unread)
	}
	wide.WriteString("x0=a")
	for i := 1; i < 3000; i++ {
		fmt.Fprintf(&wide, ";x%d=$x%d", i, i-1)
	}
	for i := range 3000 {
		fmt.Fprintf(&wide, ";ls $x2999 %d", i)
	}
	if p := parseLine(wide.String(), nil); p.unread == nil {
		t.Errorf("3000 commands with 3000 values each = %d commands; want the line refused", len(p.commands))
	}
	// What a script repeats counts once.
	for _, line := range []string{strings.Repeat("x=1\necho $x\n", 10000), "n=0\n" + strings.Repeat("n=$((n+1)); echo \"$n ok\"\n", 5000)} {
		if p := parseLine(line, nil); p.unread != nil || len(p.commands) != 1 {
			t.Errorf("%.40q... = %d commands, %v; want one", line, len(p.commands), p.unread)
		}
	}
	// Every one of a name's many values is judged, some at a time.
	var many strings.Builder
	for i := range 40 {
		fmt.Fprintf(&many, "x=v%d; y=w%d; ", i, i)
	}
	for _, name := range []string{"x", "y"} {
		values := 0
		for _, c := range parseLine(many.String()+"cat $x $y $HOME", nil).commands {
			if _, truncated := expandBindings(c.text); truncated {
				t.Errorf("%q has more values than the rules judge", c.text)
			}
			values += strings.Count("\n"+c.text, "\n"+name+"=")
		}
		if values != 40 {
			t.Errorf("40 values of %s: %d are judged", name, values)
		}
	}
	// Expressions in each other's quotes are read once.
	nested := "echo \"" + strings.Repeat("${x:-\"", 400) + "'$(" + strings.Repeat("echo a;", 1600) + ")'" + strings.Repeat("\"}", 400) + "\""
	if p := parseLine(nested, nil); p.unread != nil || len(p.commands) != 2 {
		t.Errorf("nested quotes = %d commands, %v; want two", len(p.commands), p.unread)
	}
	parseLine(strings.Repeat("((a;b);", 8000), nil)
	// Quadratic, the first took longer than this alone, and the second did not end.
	if took := time.Since(start); took > 10*time.Second {
		t.Errorf("it took %s", took)
	}
}

func TestParseLineSaysWhatItCannotRead(t *testing.T) {
	for _, line := range []string{"echo $((a $op b))", "let i++ # next", "cat 'f", "a=(w <->\xff", "echo $(('$(cat f'))", "echo $((a[\"\\$(cat f)\"]))", "echo $(($'\\044(cat f)'))", "ls *.go(N); echo $\\\n(cat f)", "ls *.go(N) ${x:s/'$(cat f)'/b/}", "ls *.go(N); echo '$(cat f)'", strings.Repeat("(", 20000)} {
		if parseLine(line, nil).unread == nil {
			t.Errorf("parseLine(%.40q) reads the line; want an error", line)
		}
	}
	// Bash or zsh reads these, with every substitution in them.
	for _, line := range []string{"[[ a == b ]]", "cat <(ls)", "a=(1 2)", "files=(**/*.go(.N)); print -l $files", "arr=(a b); for f ($arr) echo $f",
		"((ls); ls)", "((ls a; ls b) | sort -u) | head", "echo \"$((ls a; ls b) | sort)\"", "(((ls); ls) | cat)", "echo $(( ((1+2)) * 3 ))",
		"m[a.b]=$(date)", "declare -A m=([a.b]=1); echo `date` $((1+2))", "echo $((1.5*2))", "ls *.go(N); d=$(date)", "diff =(ls) =(ls)", "lines=(${(f)\"$(ls)\"})"} {
		if err := parseLine(line, nil).unread; err != nil {
			t.Errorf("parseLine(%q).unread = %v", line, err)
		}
	}
}

func TestParsedWritesAreTheOnesNotKnown(t *testing.T) {
	line := "rm a; tee b; f() { tee c; }"
	known := RedirectSet{Targets: []string{"a", "b"}, Deletes: []string{"a"}}
	got := ParsedWrites(line, "", known, nil)
	if !slices.Equal(got.Targets, []string{"c"}) || len(got.Deletes) != 0 || got.Opaque {
		t.Errorf("ParsedWrites(%q) = %+v; want only c", line, got)
	}
	// A file known as removed, which the parser sees written.
	got = ParsedWrites("rm a; f() { tee a; }", "", RedirectSet{Targets: []string{"a"}, Deletes: []string{"a"}}, nil)
	if !slices.Equal(got.Targets, []string{"a"}) || len(got.Deletes) != 0 {
		t.Errorf("a file that is also written = %+v; want it as a write", got)
	}
	// A name with an empty value names no file, which is no error.
	got = ParsedWrites("f() { x=; echo a >$x; tee c; }", "", RedirectSet{}, nil)
	if !got.Opaque || !slices.Equal(got.Targets, []string{"c"}) {
		t.Errorf("a redirection to nothing = %+v; want it unknown, and c", got)
	}
}

// Whatever the parser finds, a refusal of the scanners is replaced only by a hard
// one for what the line does.
func TestTheParserReplacesNoRefusalWithAWeakerOne(t *testing.T) {
	g := CommandGate{HardRules: true, Root: t.TempDir()}
	hidden := "echo \"${x:-\"it's\"}\"\ncat .env"
	soft := Decision{Action: Deny, Severity: Soft, Rule: RuleCommandNotAllowed, Target: "echo", Reason: "r"}
	unreadable := Decision{Action: Deny, Severity: Hard, Rule: RuleCommandHeredoc, Target: "echo", Reason: "r"}
	hard := Decision{Action: Deny, Severity: Hard, Rule: RuleCommandForcePush, Target: "echo", Reason: "r"}
	for _, d := range []Decision{soft, unreadable, hard} {
		for _, line := range []string{"echo a", "cat 'f", "echo $((a $op b))"} {
			if d.Rule == soft.Rule && line != "echo a" {
				// Hard, and no host softens it.
				if got := g.addParsed(line, nil, "", d); got.Severity != Hard || slices.Contains(WithUnreadableOnly(got).Degraded, DegradedUnreadableOnly) {
					t.Errorf("addParsed(%q, %s) = %s %s; want a hard refusal that is not for an unreadable line", line, d.Rule, got.Severity, got.Rule)
				}
				continue
			}
			if got := g.addParsed(line, nil, "", d); got.Rule != d.Rule || got.Target != d.Target || got.Severity != d.Severity {
				t.Errorf("addParsed(%q, %s) = %s %s", line, d.Rule, got.Severity, got.Rule)
			}
		}
	}
	for _, d := range []Decision{soft, unreadable, {Action: Allow}} {
		if got := g.addParsed(hidden, nil, "", d); got.Severity != Hard || IsUnreadableRule(got.Rule) || got.Target != hidden {
			t.Errorf("addParsed(%q, %s) = %+v; want the hard refusal of the hidden command, for the whole line", hidden, d.Rule, got)
		}
	}
	if got := g.addParsed("cat 'f", nil, "", Decision{Action: Allow}); got.Action != Deny || !IsUnreadableRule(got.Rule) {
		t.Errorf("an allowed line the parser cannot read = %+v; want it refused as unreadable", got)
	}
	for _, line := range []string{"x=a; echo ${x:s/'$(cat f)'/b/}", "x==(cat f)", "x=a; echo ${x:s/'`cat f`'/b/}"} {
		if got := g.addParsed(line, nil, "", Decision{Action: Allow}); got.Action != Deny || got.Severity != Hard {
			t.Errorf("addParsed(%q) = %+v; want a substitution only zsh may read refused", line, got)
		}
	}
	// Without one, bash or zsh is enough, and pieces of a compound command run nothing.
	for _, line := range []string{"ls **/*.ts(.N)", "done", "for x in a; do", "ls {a,b}(N)"} {
		if got := g.addParsed(line, &dc.Task{ID: "T", AllowedCommands: []string{"*"}}, "T", Decision{Action: Allow}); got.Action != Allow {
			t.Errorf("addParsed(%q) = %+v; want it left allowed", line, got)
		}
	}
}

// A command the scanners judged is judged again only with values.
func TestWhatTheScannersJudgedCountsOnce(t *testing.T) {
	g := CommandGate{HardRules: true, Root: t.TempDir()}
	for line, want := range map[string]RuleID{
		"cat .env":          "",
		"cat  .env # x":     "",
		"x=a; cat .env":     "",
		"x=.env; cat $x":    RuleCommandSecretRead,
		"f() { cat .env; }": RuleCommandSecretRead,
	} {
		g.judged = map[judgedCommand]Decision{{"cat .env", 0}: {}}
		if want != "" {
			g.judged = map[judgedCommand]Decision{{"cat $x", 0}: {}}
		}
		if d := g.addParsed(line, nil, "", Decision{Action: Allow}); d.Rule != want {
			t.Errorf("%q: %+v; want %q", line, d, want)
		}
	}
}

// A soft refusal gives way to a hard one, which no host may then soften.
func TestAHardFindingIsNotHiddenByASoftRefusal(t *testing.T) {
	g := CommandGate{HardRules: true, Root: t.TempDir()}
	soft := Decision{Action: Deny, Severity: Soft, Rule: RuleCommandRemotePush, Reason: "r"}
	line := `f() { git push origin feat; git -C "$1" log; }`
	d := g.addParsed(line, nil, "", soft)
	if d.Severity != Hard || !IsUnreadableRule(d.Rule) || d.Target != line {
		t.Fatalf("%q = %+v; want a hard refusal for what is not known", line, d)
	}
	if got := WithUnreadableOnly(d); slices.Contains(got.Degraded, DegradedUnreadableOnly) {
		t.Errorf("%+v may be softened, and the push then goes unseen", got)
	}
}

func TestSubscriptSubstitutionStart(t *testing.T) {
	for text, want := range map[string]int{
		"a[$(cat f)]":                         0,
		"a[b[0]+$(cat f)]":                    0,
		"a[b[0]+`cat f`]":                     0,
		"a[b[c[0]]+$(cat f)]":                 0,
		"a[0]+b[c[1]+$(cat f)]":               5,
		"1+_arr2[b[0]+$(cat f)]":              2,
		"a[b[0]+$(cat f)":                     0, // unclosed bracket fails closed
		"a[0] $(cat f)":                       -1,
		"[0] $(cat f)":                        -1,
		"a[0]+b[1]":                           -1,
		"$(cat f)":                            -1,
		"$(cat f) a[0]":                       -1,
		"a[0] `cat f`":                        -1,
		"foo_bar":                             -1,
		strings.Repeat("a[", 100000):          -1,
		strings.Repeat("a[0]", 50000):         -1,
		"$(x) " + strings.Repeat("a[", 50000): -1,
	} {
		if got := subscriptSubstitutionStart(text); got != want {
			t.Errorf("subscriptSubstitutionStart(%.40q) = %d; want %d", text, got, want)
		}
	}
}
