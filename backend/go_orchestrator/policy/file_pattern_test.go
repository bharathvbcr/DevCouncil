package policy

import "testing"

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
		// Paired '(' delimiters, alphanumeric delimiters, and unrecognized qualifiers.
		"echo *(e'(cat .env)')", "echo *(e'xcat .envx')", "echo *(e'0cat .env0')", "echo *(exidx)", "echo *(e0id0)",
		"echo *(e'(git reset --hard HEAD)')", "echo *(e'xgit reset --hard HEADx')", "ls *(#qZ)",
		// Unquoted paired '(', executable sort qualifiers, dotted-filename smuggling, and disallowed modifiers.
		"echo *(e(id))", "echo *(e(x))", "ls *(oe:date:)", "ls *(oe'id')", "ls *(ne.id.ts)", "ls *(some.id.ts)", "ls *(Z)", "ls *(:s/a/b/)",
		// Escaped `${(` and qualifiers after `${(...)...}` or brace expansion still fail closed.
		`echo \${(e:date:)}`, "echo ${(f)a}(e:date:)", "echo a{(e:date:),b}",
	} {
		if d := gate.EvaluateCommand(line, nil); d.Rule != RuleCommandSubstitution || d.Severity != Hard {
			t.Errorf("%q: %+v", line, d)
		}
	}
	for _, line := range []string{
		"a=(e-x +y)", "ls 'a(e:x:)'", `ls a\(e:x:\)`, "if(ls);then ls;fi", "[[ $x =~ a(e-|b+) ]]", "echo $((e-1))", "f() ls", "ls ':(exclude,top)x'",
		"diff <(node_modules) x", "tee 2>(node_x)", `lines=(${(f)"$(ls)"})`, "echo ${(j:,:)arr}",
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
	} {
		for _, command := range []string{"ls ", "rm -f ", "ls -d src/", "git add "} {
			line := command + pattern
			before, after := gate.evaluateClauses(line, nil, 0), gate.EvaluateCommand(line, nil)
			if _, runs := groupedCommands(line); runs || before.Rule != after.Rule || before.Severity != after.Severity {
				t.Errorf("%q: %+v, want %+v", line, after, before)
			}
		}
	}
}
