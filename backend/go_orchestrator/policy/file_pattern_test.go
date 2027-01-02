package policy

import (
	"strings"
	"testing"
	"time"
)

// Which files a pattern names is for the pattern to say, and for no command.
func TestAPatternThatRunsACommandIsRefused(t *testing.T) {
	gate := groupGate(t)
	for _, line := range []string{
		`ls a.txt(e:'date':)`, `ls *(.Ne:"date":)`, `ls "a"*(#qe:date:)`, `ls $x(-e:'date':)`, "ls *(+name)", "ls *(N+name)", `ls *(+"name")`,
		`ls *(e{date})`, `x=(*(e:'date':))`, `echo "$(ls *(e:'date':))"`, "(ls *(+name))",
		// Other signs can stand around the command, and be quoted.
		"ls *(e_date_)", "ls *(e.date.)", "ls *(e-date-:t)", "ls *(e/date/)", "ls *(e[date])", "ls *(e=date=,N)", "ls *(.e_'rm x'_N)", `ls *(e_rm\ x_N)`,
		"ls *(e_'date_')", "ls *(e'_date_')", "ls *('e':date:)", `ls *("e:date:")`, "ls *('+name')", "ls *(+$X)", "ls *(e'!date!')", "ls *(e\\\n:date:)",
		"ls *(e:$(date):)", `ls *(e:"$(echo "date")":)`, "ls *(e:`date`:)", "ls *(e_$(date)_)", "ls *(e:'echo $X':)", "ls *(e_'echo $X'_)", "ls *(#qe:'a|b':)",
		"ls *(L+0+name)", "ls *(f:u+x:+name)", "ls *(f:u:+name)", "ls *(f::+name)", "ls *(f:u+x:e:date:)", "ls *(Lk+10e:date:)",
		// Behind another bracket, and where else a pattern can stand.
		"ls (z|q)(e:'date':)", "ls <->(e:'date':)", "ls <1-9>(e:'date':)", "for f in (a|b)(e:date:); do true; done", "[[ -n *(#qe:date:) ]]",
		"echo ${a:-*(e:date:)}", "echo ${a#(}; ls *(e:date:)",
		// Any character can stand around the command, and a bracket is closed by
		// its other half (#1069). zsh 5.9 ran the command in every one of these.
		"echo *(exidx)", "echo *(e0id0)", "echo *(e'(id)')", "echo *(e'xcat .envx')", "echo *(e'(cat .env)')", "echo *(e'(git reset --hard HEAD)')",
		"echo *(oe'(id)')", "echo *(oexidx)", "echo *(ne.id.ts)", "echo *(some.id.ts)", "echo @(e'(id)')", "echo b+(e'(id)')", "echo !(ex'id 'x)",
		// Behind each kind of qualifier.
		"echo *(Fe.pwd.N)", "echo *(/Fexidx)", "echo *(.Y1e.pwd.)", "echo *(^Yexidx)", "echo *(P:x:exidx)", "echo *(P'(x)'e'(id)')", "echo *(u0exidx)",
		"echo *(u$UID''exidx)", "echo *(f644exidx)", "echo *(f:u+rwx:exidx)", "echo *(mh-1exidx)", "echo *(Lk+1exidx)", "echo *(om[1]exidx)",
		"echo *(%bexidx)", "echo *(.^-exidx)", "echo *(.,exidx)", "echo *(d5exidx)", "echo *(exidx:t)",
		// What stands behind it may come to nothing.
		`echo *(exidx)""`, "echo *(exidx)$NONE", "echo *(exidx){,x}", "(echo *(exidx))", "x=$(echo *(exidx))", "((echo *(exidx)); true)",
		"echo $((1+$(ls *(exidx) | wc -l)))",
		// With `#q` brackets and choices are qualifiers too.
		"echo *(#qe(id))", "echo *(#qoe(id)N)", "echo *(#qP(x)e(id))", "echo *(#qexid|catx)", "echo *(#qexidx)(N)",
		// Nested parentheses and paired brackets inside qualifiers.
		"echo *(#qe((id)))", "echo *(#qe:((1)); id:)", "echo *(#qe:( (id) ):)", "echo *(#qP((a))e(id))", "echo *(e'((id))')", "case x in a) echo *(e'((id))');; esac",
		"echo *(#qe[[id]])", "echo *(#qe{{id}})", "echo *(#qe< <id> >)", "echo *(e'[[id]]')", "echo *(e'{{id}}')", "echo *(e'<<id>>')", "echo *(#qP((a))u((root))e(id))",
		// A substitution can leave any of it, and zsh runs one in an index.
		"echo *($(cat names))", "echo *(.$(cat names))", "echo *(ex$(print idx))", "echo *(e$X)", "echo *(ex$X)", "echo *(['$(id)'])",
		// Outside quotes too, a space is one more character to zsh.
		"echo *(e:touch x:)", "echo *(exrm -rf srcx)", "echo *(e: id :)", "echo *(ne:rm x:N)", "echo a.txt(e:rm x:) b", "echo *(e:rm\tx:)", "echo *(e:rm\nx:)",
		"ls *(e:date # x:)", "echo !(e:rm x:)", "x=1; for x in 1; do ls *(e:rm x:); done", "echo *(e:echo $(id) x:)",
		// Among the words of a loop or of a condition, and where output leads.
		"for f in *(exidx); do :; done", "select f in *(exidx); do break; done",
		"foreach f (*(exidx)); :; end", "if ls *(exidx); then :; fi", "if a; then b; elif ls *(exidx); then c; fi",
		"while ls *(exidx); do break; done", "until ls *(exidx); do :; done", "repeat 1 ls *(exidx)", "! ls *(exidx)", "> *(exidx) cat", "cat < *(exidx)",
		"{ :; } > *(exidx)", "x=(*(exidx))", "for case in *(exidx); do :; done",
		// Around a case, whose patterns are none.
		"(case x in a) true;; esac; ls *(exidx))", `find . -exec ls {} \;;*(exidx)`, "(case x in a) ls *(exidx);; esac)", "$( (case x in a) ls *(exidx);; esac) )", "$(case x in (a) ls *(exidx);; esac)",
		"case x in a) ls *(exidx);; esac", "case x in (a) ls *(exidx);; esac", "case x in a) ls;; esac | ls *(exidx)", "case x in a) ls;; b) ls *(exidx);; esac", "case x in a|b) ls | ls *(exidx);; esac",
		"case x in\na) ls *(exidx);; esac", "case x in\na)\nls *(exidx);; esac", "case x in\na) ls;;\nesac\nls *(exidx)", "case x in\na) ls;;\n\nesac\n*(exidx)", "case x in\nesac\n*(exidx)",
		"case x in esac\n*(exidx)", "case x in esac | *(exidx)", "case x { a) ls;; }\n*(exidx)", "case x { a) ls;;\n}\n*(exidx)", "case x { a) ls;; } | *(exidx)",
		"(case x in\na) *(exidx);; esac)", "time(case x in a) *(exidx);; esac)", "time(case x in\na) *(exidx);; esac)", "!(case x in a) *(exidx);; esac)",
		"case x in\n(a|b) *(exidx);; esac", "case x in\na(b)) *(exidx);; esac", "find . -exec ls {} \\;;\n*(exidx)", "case x in a) ls;\n*(exidx);; esac",
		"case x {}\n*(exidx)", "case x in a) ls;; b) *(exidx);; esac", "case x in a) ls;; b|c)\n*(exidx);; esac", "(case x in a) ls;; b) *(exidx);; esac)", "case x in a) ls;; esac || *(exidx)", "for ((;;))\n*(exidx)",
	} {
		if d := gate.EvaluateCommand(line, nil); d.Rule != RuleCommandSubstitution || d.Severity != Hard {
			t.Errorf("%q: %+v", line, d)
		}
	}
	// These are refused for a word that is no path here too, so the rule says little.
	for _, line := range []string{
		"ls (a|*)(e:rm x:)", "for f in a *(e:rm x:) b; do :; done", "for f in *(e:date:); do :; done", "for f (*(exidx)) :",
		"select f in ?(e:rm x:); do break; done", "for f in !(e:rm x:); do :; done",
	} {
		if _, runs := groupedCommands(line); !runs || gate.EvaluateCommand(line, nil).Severity != Hard {
			t.Errorf("%q is not taken for a pattern that runs a command", line)
		}
	}
	for _, line := range []string{
		// No pattern stands here, whatever its letters say.
		"case $x in *(tests)) ls;; esac", "case $x in a) ls;; *(tests)) ls;; esac", "case $x in *(tests)|b*(tests)) ls;; esac", "case $x in a) ls;; *(tests)|b) ls;; esac", "case $x in a) ls ;& *(tests)) ls;; esac", "case $x in(tests) ls;; esac",
		"case $x in\n*(tests)) ls;; esac", "case $x in\n\n\t*(tests)) ls;; esac", "case $x in a) ls;;\n*(tests)) ls;; esac", "case $x in\n  a) ls ;;\n\n  *(tests)) ls ;;\nesac",
		"case $x in # a note\n*(tests)) ls;; esac", "case $x in a) ls;; # a note\n*(tests)) ls;; esac", "case $x in a) ls;&\n*(tests)) ls;; esac", "case $x in\n*(tests)|\nb*(tests)) ls;; esac",
		"case $x in\n(a) ls;;\n*(tests)) ls;; esac", "case $x in a) ls;; *(tests)|b*(tests)) ls;; esac",
		"if(tests);then ls;fi", "while(tests);do ls;done", "for((i=0;i<3;i++));do ls;done", "for ((i=0; i < n*(tests - 1); i++)); do ls; done", "echo $((n * (tests + 1)))",
		"a=(tests e:x y:)", "a+=(e:rm x:)", "declare -a a=(e:rm x:)", "f() { ls; }", "f()(ls -la)", "f () (e:rm x:)", "(e:rm x:)", "true && (tests a b)", "time(tests)",
		"for f in *; do ls; done", "for f in *.go src/*.ts; do ls; done", "for f in $(ls); do ls; done", "for f in *(.N); do ls; done", "for f in !(tests|b); do ls; done",
		"for f in *(om[1,3]) **/*(/^F); do ls; done", "select f in *.@(jpe|jpg); do break; done", "if ls *.log?(.gz); then ls; fi", "while read -r f; do ls; done < <(ls *.@(e|f))",
		"echo a(see the docs)", "foo(bar baz)", "echo $((w*(end-n)))", "x=$(( (a+b)*(tests) ))", "for ((i=0;i<n*(tests);i++)); do ls; done", "((n*(tests)))", "ls !($(cat names))", "ls @(a|$(cat names)).ts",
		"ls *(om[1,$(nproc)])", "ls *(mh-$(cat n))", "ls *(u$(id -u))",
		"a=(e-x +y)", "ls 'a(e:x:)'", `ls a\(e:x:\)`, "if(ls);then ls;fi", "[[ $x =~ a(e-|b+) ]]", "echo $((e-1))", "f() ls", "ls ':(exclude,top)x'",
		"diff <(node_modules) x", "tee 2>(node_x)",
	} {
		if _, runs := groupedCommands(line); runs {
			t.Errorf("%q is taken for a pattern that runs a command", line)
		}
	}
}

// Patterns people use every day, in bash and zsh. None runs a command, so none
// may be refused for one, and what they get is what they got.
func TestEverydayPatternsAreNoCommands(t *testing.T) {
	gate := groupGate(t)
	for _, pattern := range []string{
		// Choices of names (extglob, KSH_GLOB).
		"!(node_modules)", "!(node_modules|dist)", "!(node_modules|dist|.env.example)", "@(vite.config.ts)", "@(vite.config.ts|vite.config.js)",
		"+(src/file.ts)", "!(package.json)", "!(package.json|package-lock.json)", "!(package*.json)", "!(vite*)", "!(*.min.js)", "@(readme|license)*",
		"@(release-1.2|release-1.3)", "!(release-notes).md", "*.@(jpe|jpg|png)", "*.@(e|f)", "*.+(e|f)", "*.!(tar.gz|zip)", "?(the-)file.txt",
		"@(node/a|node/b).ts", "+(page/index.tsx)", "@(core/node/x.ts)", "+(file[0-9])", "+(file[0-9][0-9]).log", "+([0-9])", "*([a-z])", "+([[:digit:]])",
		"file+(_old|.bak)", "!(file?)", "!(file{1,2}.txt)", "!(cache,v)", "@(the=x)", "@(me@home)", "@(notepad++)", "@(g++|c++)", "@(libstdc++).so",
		"!(gtk+3.0)", `!("my file.txt")`, `!("node_modules")`, `!(a\ file.txt)`, "!($name)", "!($name.txt)", "!(${name}_x)", "!(${name}/${file}.txt)",
		"!(.eslintrc.js)", "!(__pycache__)", "!(some_file_name.py)", "!(one-two-three)", "*(some.file.name.ts)",
		// Qualifiers of zsh without a command.
		"*(N)", "*(.)", "*(/)", "*(@)", "*(*)", "*(.N)", "*(-.)", "*(^/)", "*(om)", "*(om[1])", "*(om[1,3])", "*(.om[1,10])", "*(On)", "*(D)", "*(Lk+10)", "*(LM+5)",
		"*(Lm-1)", "*(L0)", "*(L+0)", "*(LG+1)", "*(mh+1)", "*(mh-1)", "*(m+7)", "*(md+7)", "*(mw+2)", "*(mM+6)", "*(ms+30)", "*(am+5)", "*(ch-3)", "*(l+1)",
		"*(.Lk+100om)", "*(.mh-1,/)", "*(:t)", "*(:t:r)", "*(.:t:r)", "*(:h:e)", "*(.:e)", "*(u0)", "*(f644)", "*(f:u+x:)", "*(f:u+rx,o-w:)", "*(R)", "*(x)", "*(oe)", "*(n)",
		"**/*(.)", "**/*.ts(.N)", "(a|b)", "(a|b)*(.)", "(a|b)(.)", "<->(.)", "<1-9>(N)", "(#i)readme*", "*(#i)a", "*(#q.N)", "*~*.txt(.)", "^*.txt(.)", "*.(jpe|png)",
		"(node_modules|dist)(/)", "(^node_modules/)#*.ts", "*(node_modules|dist)(N)",
		"**/*(/^F)", "*(F)", "*(.Y1)", "*(.Y1N)", "*(:A)", "*(:a)", "*(:P)", "*(:q)", "*(:s/a/b/)", "*(:e:e)", "*(d5)", "*(%b)", "*(u:root:)", "*(P:x:)",
		"*(om[1,$n])", "*(u$UID)", "*(mh-$n)", "*($name)", "*(#qu(root))", "*(#q.|/)",
		// Zsh finds a command in these too, and only runs it for a file named
		// `!`, `@` or `+`. In bash they are names.
		"!(tests)", "@(tests)", "+(tests)", "!(tests|dist)", "!(node.config.ts)", "!(some.module.ts)", "!(test*s)", `!("tests")`,
		// Choices that begin like a command and do not end like one.
		"*.log?(.gz)", "*.yml?(.bak)", "*.htm?(l)", "*(foo)", "*(else)", "*(e-b)", "*(even)", "*(eleven-lines)", "*(exidx.Z)", "*(e(id))", "*(exidx|b)", "?(tests).go", "*(tests)/x",
	} {
		for _, command := range []string{"ls ", "rm -f ", "ls -d src/", "git add "} {
			line := command + pattern
			before, after := gate.evaluateClauses(line, nil, 0), gate.EvaluateCommand(line, nil)
			if _, runs := groupedCommands("for f in " + pattern + " b; do ls; done"); runs {
				t.Errorf("%q in a loop is taken for a pattern that runs a command", pattern)
			}
			if _, runs := groupedCommands(line); runs || before.Rule != after.Rule || before.Severity != after.Severity {
				t.Errorf("%q: %+v, want %+v", line, after, before)
			}
		}
	}
}

// Every bracket of a line is looked into, so none may be read to its end again
// for each bracket around it. Reading them so takes the square of the length,
// many seconds here.
func TestBracketsInBracketsAreReadOnce(t *testing.T) {
	for _, piece := range []string{"x(", "*(#q", "x(#q(a)", "((", "x(e'(", "x(a|", "`x("} {
		opened := maxCommandBytes / (len(piece) + 1)
		for _, line := range []string{
			strings.Repeat(piece, opened) + strings.Repeat(")", opened),
			strings.Repeat(piece, maxCommandBytes/len(piece)),
			strings.Repeat(piece+")", opened),
		} {
			fastest := time.Hour
			for range 3 {
				start := time.Now()
				groupedCommands(line)
				fastest = min(fastest, time.Since(start))
			}
			if fastest > 2*time.Second {
				t.Errorf("%d bytes of %q took %s", len(line), piece, fastest)
			}
		}
	}
}

func TestNestedQualifierDepthAndUnbalancedArguments(t *testing.T) {
	gate := groupGate(t)

	// Within the nesting cap, balanced nested parens running a command are refused.
	withinCap := "echo *(#qe" + strings.Repeat("(", 8) + "id" + strings.Repeat(")", 8) + ")"
	if d := gate.EvaluateCommand(withinCap, nil); d.Rule != RuleCommandSubstitution || d.Severity != Hard {
		t.Errorf("withinCap: %+v", d)
	}

	// Exceeding the nesting cap behind #q fails closed.
	overCap := "echo *(#qe" + strings.Repeat("(", maxQualifierDepth+2) + "id" + strings.Repeat(")", maxQualifierDepth+2) + ")"
	if d := gate.EvaluateCommand(overCap, nil); d.Rule != RuleCommandSubstitution || d.Severity != Hard {
		t.Errorf("overCap: %+v", d)
	}

	// Unbalanced nested paired arguments return ok=false without panicking or advancing out of bounds.
	for _, tc := range []struct {
		text string
		idx  int
	}{
		{"e((id)", 1},
		{"e[[id]", 1},
		{"e{{id}", 1},
		{"e<<id>", 1},
		{"e(", 1},
		{"e", 1},
	} {
		end, empty, ok := afterArgument([]rune(tc.text), tc.idx)
		if ok || empty || end > len([]rune(tc.text)) {
			t.Errorf("afterArgument(%q, %d) = (%d, %v, %v), want ok=false, empty=false, end<=len", tc.text, tc.idx, end, empty, ok)
		}
	}
}
