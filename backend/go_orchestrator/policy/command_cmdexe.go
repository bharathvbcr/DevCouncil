package policy

import (
	"fmt"
	"path"
	"slices"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// cmd.exe's /C switch runs a command string, the way sh -c does, and GitPulse
// runs a worktree's setup command that way on Windows. It hands the gate the
// argv it spawns rendered as POSIX words (render_command: an argument that holds
// anything but a safe character is single-quoted, an embedded ' written '\''),
// so `cmd /C 'echo boom 1>&2 & exit 3'` reaches the gate with the command string
// as one quoted word. shellWords dequotes that word back to the argv element,
// and the element is what the gate models: the string cmd.exe is handed.
//
// The model is narrow on purpose. It covers `cmd` or `cmd.exe` (any case) as
// the first word, then any of /S and /D, then /C, then exactly one word: the
// command string. Inside the string it covers commands of plain words joined
// by &, &&, | and ||, double quotes that balance, and the redirections >, >>, <
// and N>&M. Read that way, the string splits into the same commands, words and
// redirections under cmd.exe's grammar as under sh's, so each command is judged
// by this same gate, exactly as a substitution span is (evaluate, one level
// deeper), and the files they write are judged by the redirect rung (see
// redirectScan.descendCmdStrings). The line is admitted iff every command in
// the string is.
//
// Everything outside that subset is refused, because there the two grammars
// part and a verdict about the gate's reading would be a verdict about a
// command cmd.exe does not run: its escape (^), its expansions (%VAR%, and
// !VAR! where delayed expansion is on), parentheses, quotes that do not
// balance or that cmd.exe reads differently from sh (', "" and a backslash
// before a quote), characters sh expands or splits on and cmd.exe passes
// through ($, `, \, ;, #, ~, globs, braces, @, :), , and = outside quotes
// (where a .cmd or .bat script splits its parameters), control and non-ASCII
// characters, a command word cmd.exe reads as one of its built-ins or splits
// differently (cd.., echo., type, set, start, …), a word in another case or
// with an extension (the gate knows cp, not cp.exe), and cmd itself inside the
// string. /K and every other switch are refused.
//
// What stays outside the model, and bounds what admitting a line here means:
// AutoRun commands (cmd.exe runs them before the string unless /D is given;
// they are machine configuration, not the line); how the spawner re-quotes the
// argument for CreateProcess, which for a string holding double quotes can
// leave literal quote characters in a program's arguments; cmd.exe's rule that
// keeps the outer quotes when the whole string names an executable whose name
// holds a space (/S turns that rule off); and the current directory, which
// cmd.exe searches for a program before PATH, as CreateProcess does; and what
// a .cmd or .bat script a program name resolves to does with its arguments
// (one that expands %~1 unquoted re-reads a quoted & | < > as operators).

// cmdString is what reading one clause as a cmd.exe invocation found.
type cmdString struct {
	// runs reports that the clause hands cmd.exe a command string: its command
	// word is cmd or cmd.exe and a later word is a /C or /K switch. A clause
	// that runs cmd with no command string is not this model's to judge.
	runs bool
	// inner is the command string, set when the clause has the modelled shape
	// and the string reads the same to cmd.exe as to this gate.
	inner string
	// rule and reason refuse a clause that runs a command string the gate
	// cannot read faithfully.
	rule   RuleID
	reason string
}

// cmdBuiltins are cmd.exe's internal commands. cmd.exe runs them itself, under
// rules of its own that no table of this gate describes, so a name here is not
// the program of that name the gate may know: `type` reads a file where sh's
// type is inert, `set PATH=…` changes which program the next command runs.
var cmdBuiltins = map[string]bool{
	"assoc": true, "break": true, "call": true, "cd": true, "chdir": true, "cls": true, "color": true,
	"copy": true, "date": true, "del": true, "dir": true, "dpath": true, "echo": true, "endlocal": true,
	"erase": true, "exit": true, "for": true, "ftype": true, "goto": true, "if": true, "keys": true,
	"md": true, "mkdir": true, "mklink": true, "move": true, "path": true, "pause": true, "popd": true,
	"prompt": true, "pushd": true, "rd": true, "rem": true, "ren": true, "rename": true, "rmdir": true,
	"set": true, "setlocal": true, "shift": true, "start": true, "time": true, "title": true, "type": true,
	"ver": true, "verify": true, "vol": true,
}

// cmdModelledBuiltins are the built-ins whose sh namesake the gate judges the
// same way: echo prints its words and exit ends the shell.
var cmdModelledBuiltins = map[string]bool{"echo": true, "exit": true}

// cmdNameCollisions are Windows programs that share a name with one the gate
// tables as read-only, and write: sort.exe takes /O FILE.
var cmdNameCollisions = map[string]bool{"sort": true}

// cmdRefusedChars are the characters a command string may not hold anywhere,
// quoted or not: cmd.exe's metacharacters, and those sh reads and cmd.exe
// passes through. See the comment at the top of this file.
const cmdRefusedChars = "^%!()\\'$`;#~*?[]{}@:"

// readCmdString reads a clause as a cmd.exe invocation.
func readCmdString(words []shellWord) cmdString {
	at := argumentCommandWord(words)
	if at < 0 || !isCmdProgram(words[at].text) {
		return cmdString{}
	}
	hasString := false
	for i := at + 1; i < len(words) && !hasString; i++ {
		if target, isRedirect := redirectionPrefix(words[i].text); isRedirect && !words[i].quotedHead {
			if target {
				i++
			}
			continue
		}
		hasString = cmdStringSwitch(words[i].text)
	}
	if !hasString {
		return cmdString{}
	}
	refuse := func(format string, args ...any) cmdString {
		return cmdString{runs: true, rule: RuleCommandOperandUnverifiable, reason: fmt.Sprintf(format, args...) +
			" The gate models cmd.exe only as `cmd [/S] [/D] /C \"<command>\"`: the first word of the command, " +
			"then /S or /D, then /C, then one quoted command string."}
	}
	if at != 0 || !strings.EqualFold(words[0].text, "cmd") && !strings.EqualFold(words[0].text, "cmd.exe") {
		return refuse("`%s` is handed a command string behind an assignment, a redirection, a wrapper or a path, "+
			"so what runs it, and how, is not the modelled invocation.", words[at].text)
	}
	for _, w := range words {
		if w.expands {
			return refuse("`%s` is expanded by the shell, so the command string cmd.exe runs cannot be read from the line.", w.text)
		}
	}
	i := 1
	for i < len(words) && (strings.EqualFold(words[i].text, "/s") || strings.EqualFold(words[i].text, "/d")) {
		i++
	}
	if i >= len(words) || !strings.EqualFold(words[i].text, "/c") {
		switchWord := "the end of the line"
		if i < len(words) {
			switchWord = "`" + words[i].text + "`"
		}
		return refuse("cmd.exe is handed %s where only /S and /D, then /C, are modelled: /K keeps the interpreter "+
			"reading commands the line does not show, and every other switch changes how it reads the string.", switchWord)
	}
	if n := len(words) - i - 1; n != 1 {
		return refuse("cmd.exe is handed %d words after /C, and it joins them into one command string under rules "+
			"the gate does not model.", n)
	}
	inner := words[i+1].text
	if rule, reason := cmdStringUnfaithful(inner); reason != "" {
		return cmdString{runs: true, rule: rule, reason: reason}
	}
	return cmdString{runs: true, inner: inner}
}

// isCmdProgram reports whether a command word runs cmd.exe, by name or path.
func isCmdProgram(word string) bool {
	base := strings.ToLower(path.Base(strings.ReplaceAll(word, `\`, "/")))
	return base == "cmd" || base == "cmd.exe"
}

// cmdStringSwitch reports whether a word holds the switch that hands cmd.exe
// a command string: /C or /K, alone, after other one-letter switches (/S/C,
// /V:ON/C) or with the string attached (/Cecho). A path such as /home/x is not
// a run of switches and is not read as one.
func cmdStringSwitch(word string) bool {
	rest := strings.ToLower(word)
	for len(rest) >= 2 && rest[0] == '/' {
		if rest[1] == 'c' || rest[1] == 'k' {
			return true
		}
		rest = rest[2:]
		if strings.HasPrefix(rest, ":") {
			next := strings.IndexByte(rest, '/')
			if next < 0 {
				return false
			}
			rest = rest[next:]
		}
	}
	return false
}

// cmdStringUnfaithful reports why cmd.exe would read a command string other
// than as this gate reads it, or "" when the two readings agree.
func cmdStringUnfaithful(s string) (RuleID, string) {
	reparse := func(format string, args ...any) (RuleID, string) {
		return RuleCommandReparse, "`cmd /C` re-parses its command string as cmd.exe code, and this one " +
			fmt.Sprintf(format, args...) + ", which the gate cannot read the way cmd.exe does. Use a string of " +
			"plain commands joined by &, &&, | or ||, or run the commands without cmd /C."
	}
	if strings.TrimSpace(s) == "" {
		return reparse("is empty")
	}
	var segments []string
	start, inQuote := 0, false
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '\t':
		case c < 0x20 || c > 0x7e:
			return reparse("holds a control or non-ASCII character (%#x)", c)
		case strings.IndexByte(cmdRefusedChars, c) >= 0:
			return reparse("holds `%c`", c)
		}
		if c == '"' {
			if i+1 < len(s) && s[i+1] == '"' {
				return reparse("holds two adjacent quotes")
			}
			inQuote = !inQuote
			continue
		}
		if inQuote {
			continue
		}
		switch c {
		case ',', '=':
			// A bare program name may resolve to a .cmd or .bat script, whose
			// parameters split at , and = as well as at spaces, so `tool a,../x`
			// would hand it ../x as an argument of its own while the gate judged
			// one word. Quoted, they stay one parameter.
			return reparse("holds `%c` outside quotes, where a batch script splits its arguments and sh does not", c)
		case '<', '>':
			next, reason := cmdRedirection(s, i)
			if reason != "" {
				return reparse("%s", reason)
			}
			i = next - 1
		case '&', '|':
			if i+1 < len(s) && (c == '&' && s[i+1] == '>' || c == '|' && s[i+1] == '&') {
				return reparse("holds `%s`", s[i:i+2])
			}
			segments = append(segments, strings.TrimSpace(s[start:i]))
			if i+1 < len(s) && s[i+1] == c {
				i++
			}
			start = i + 1
		}
	}
	if inQuote {
		return reparse("has quotes that do not balance")
	}
	segments = append(segments, strings.TrimSpace(s[start:]))
	if slices.Contains(segments, "") {
		return reparse("has an operator with no command on one side")
	}
	// The ladder judges the string through SplitCommandChain, so the commands
	// it reads there must be the commands read here. A disagreement means one
	// of the two readings is wrong, and which one is not known here.
	if !slices.Equal(SplitCommandChain(s), segments) {
		return reparse("splits into commands differently under sh's grammar than under cmd.exe's")
	}
	for _, segment := range segments {
		if rule, reason := cmdCommandWordUnmodelled(segment); reason != "" {
			return rule, reason
		}
	}
	return "", ""
}

// cmdRedirection checks the redirection operator at s[i] (< or >) and returns
// the index just past it.
func cmdRedirection(s string, i int) (int, string) {
	isDigit := func(c byte) bool { return c >= '0' && c <= '9' }
	wordEnd := func(k int) bool { return k >= len(s) || strings.IndexByte(" \t&|", s[k]) >= 0 }
	// A descriptor number is one only as a word of its own; cmd.exe and sh
	// disagree about `a2>f`.
	if i >= 2 && isDigit(s[i-1]) && !wordEnd(i-2) {
		return 0, "writes a descriptor number against a word (`" + s[i-2:i+1] + "`)"
	}
	j := i + 1
	if s[i] == '>' && j < len(s) && s[j] == '>' {
		j++
	}
	if j < len(s) {
		switch s[j] {
		case '&':
			// N>&M duplicates a descriptor, a single digit as a word's end.
			if s[i] == '>' && j == i+1 && j+1 < len(s) && isDigit(s[j+1]) && wordEnd(j+2) {
				return j + 2, ""
			}
			return 0, "holds `" + s[i:j+1] + "`, which cmd.exe and sh read differently"
		case '<', '>', '|':
			return 0, "holds `" + s[i:j+1] + "`"
		}
	}
	k := j
	for k < len(s) && (s[k] == ' ' || s[k] == '\t') {
		k++
	}
	if k >= len(s) || strings.IndexByte("&|<>", s[k]) >= 0 {
		return 0, "has a redirection that names no file"
	}
	return j, ""
}

// cmdCommandWordUnmodelled reports why the command word of one command in a
// command string is not one cmd.exe and the gate read alike, or "".
func cmdCommandWordUnmodelled(segment string) (RuleID, string) {
	words := shellWords(segment)
	unmodelled := func(format string, args ...any) (RuleID, string) {
		return RuleCommandOperandUnverifiable, "`cmd /C` runs `" + clipForReason(segment) + "`, and " +
			fmt.Sprintf(format, args...) + "."
	}
	if len(words) == 0 {
		return RuleCommandReparse, "`cmd /C` holds an empty command."
	}
	word := words[0]
	if _, isRedirect := redirectionPrefix(word.text); isRedirect || word.quotedHead {
		return unmodelled("its command word is quoted or is a redirection, which cmd.exe resolves differently from sh; " +
			"start the command with the bare program name")
	}
	name := word.text
	if base, _, _ := strings.Cut(name, "."); base == "cmd" {
		return RuleCommandReparse, "`cmd /C` runs `" + clipForReason(segment) + "`, a second cmd.exe, " +
			"whose own command string the gate does not read. Run the commands directly."
	}
	if !cmdWordShape(name) {
		return unmodelled("its command word `%s` is not a bare lower-case name of letters, digits, `_` and `-`: "+
			"cmd.exe finds programs without regard to case, reads `cd..` and `echo.` as its built-ins, and the "+
			"gate knows what a program writes by its bare name (`cp`, not `cp.exe`), so name the program that way", name)
	}
	switch {
	case cmdModelledBuiltins[name]:
		return "", ""
	case cmdBuiltins[name]:
		return unmodelled("`%s` is a cmd.exe built-in, which the gate has no model of; run a program, "+
			"or run the step without cmd /C", name)
	case cmdNameCollisions[name]:
		return unmodelled("`%s` is a Windows program that writes files the gate's program of that name does not; "+
			"run the step without cmd /C", name)
	}
	return "", ""
}

// cmdWordShape reports whether a command word is a bare lower-case program
// name, with no extension.
func cmdWordShape(word string) bool {
	for i := 0; i < len(word); i++ {
		c := word[i]
		alnum := c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || c == '_'
		if !alnum && (i == 0 || c != '-') {
			return false
		}
	}
	return word != ""
}

// judgeCmdString judges a clause that hands cmd.exe a command string: a string
// the gate cannot read is refused, and one it can is judged by this same gate,
// one level deeper, as a substitution span is.
func (g CommandGate) judgeCmdString(f *clauseFindings, cs cmdString, normalized string, task *dc.Task, taskID string, depth int) Decision {
	switch {
	case cs.reason != "":
		f.noteUnreadable(g.noteHardRules(deny(cs.rule, cs.reason, normalized, taskID)))
	case depth >= maxSubstitutionDepth:
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandReparse,
			"`cmd /C` nested beyond the analysis limit is not allowed; run the inner commands separately.",
			normalized, taskID)))
	default:
		d := g.evaluate(cs.inner, task, depth+1)
		if d.Action == Deny {
			d.Reason = fmt.Sprintf("`cmd /C` runs `%s`, which was denied: %s", clipForReason(cs.inner), d.Reason)
			d.Target = normalized
		}
		if hard, stop := f.noteInner(d); stop {
			return hard
		}
	}
	if d, found := f.verdict(); found {
		return d
	}
	return g.noteHardRules(allow("`cmd /C` allowed: every command in its string was admitted.", normalized, taskID))
}

// descendCmdStrings reads the command string of every clause that hands one to
// cmd.exe as the command line it is: its redirections and the files its
// commands write are this line's writes (descend, as for a substitution span).
// A string the gate cannot read writes files nobody named, so the line is
// opaque, with the reason the ladder gives for refusing it.
func (s *redirectScan) descendCmdStrings(command string) error {
	for _, clause := range SplitCommandChain(command) {
		cs := readCmdString(shellWords(clause))
		switch {
		case !cs.runs:
		case cs.reason != "":
			s.opaque = true
			if s.opaqueReason == "" {
				s.opaqueReason = "This command hands cmd.exe a command string the gate cannot read, so the files it " +
					"writes were not judged: " + cs.reason
			}
		default:
			if err := s.descend(cs.inner); err != nil {
				return err
			}
		}
	}
	return nil
}
