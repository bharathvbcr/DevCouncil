package policy

import (
	"fmt"
	"os"
	"path/filepath"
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
// The model owns every run of the cmd program: by any spelling Windows
// resolves to it (any case, a path or drive prefix, trailing dots and spaces,
// ::$DATA), in command position or behind a wrapper (`xargs cmd`), with or
// without a command string. It admits exactly one shape: `cmd` or `cmd.exe`
// as the first word, then any of /S and /D, then /C, then exactly one word,
// the command string. Every other run of cmd is refused hard, and its writes
// are opaque, in every posture: cmd.exe reads /R as /C, finds a switch inside
// a word, and with no /C runs whatever arrives on its input.
//
// Inside the string the model covers commands of plain words joined by &, &&,
// | and ||, and the redirections >, >>, < and N>&M. Read that way, the string
// splits into the same commands, words and redirections under cmd.exe's
// grammar as under sh's, so each command is judged by this same gate, exactly
// as a substitution span is (evaluate, one level deeper), and the files they
// write are judged by the redirect rung (redirectScan.descendCmdStrings).
// Paths in it are also read the Windows way (cmdWindowsPaths), and both
// readings are judged. The line is admitted iff every command in the string
// is, under both.
//
// Everything outside that subset is refused, because there the readings part
// and a verdict about the gate's reading would be a verdict about a command
// that does not run: cmd.exe's escape (^), its expansions (%VAR%, and !VAR!
// where delayed expansion is on), parentheses, any double quote (the spawner
// writes it as \", which cmd.exe and the program's C runtime read
// differently), ', characters sh expands or splits on and cmd.exe passes
// through ($, `, \, ;, #, ~, globs, braces, @, :), , and = (where a .cmd or
// .bat script splits its parameters), control and non-ASCII characters, a
// command word cmd.exe reads as one of its built-ins or splits differently
// (cd.., echo., type, set, start, …), a word in another case or with an
// extension (the gate knows cp, not cp.exe), any program outside the gate's
// modelled allowlist (including Windows writers such as sort, expand, replace,
// xcopy, robocopy, certutil, makecab, and unmodelled custom tools), and cmd
// itself inside the string.
//
// cmd.exe looks in its working directory for a program before PATH, so the
// model also refuses a string that writes a file cmd.exe could run
// (cmdWritesProgram) and one whose program has a file planted in the root
// (cmdPlantedProgram, which also covers cmd.exe keeping the outer quotes when
// /S is absent and the whole string names a file there).
//
// What stays outside the model, and bounds what admitting a line here means:
// AutoRun commands (cmd.exe runs them before the string unless /D is given;
// they are machine configuration, not the line); a program planted in a PATH
// directory rather than the working directory; what a .cmd or .bat script a
// program name resolves to does with its arguments; and, on a plane that
// judges writes without the root (gate.EvaluateRedirects with no root, as
// Manvi's serve plane calls it), a planted program is refused by the ladder
// alone, under a rule a host may soften. GitPulse could close the first two
// by spawning `cmd /D /S /C` with NoDefaultCurrentDirectoryInExePath set;
// those are GitPulse changes.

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

// cmdShellOnlyBuiltins are sh builtins the gate tables as inert or read-only
// that are no builtin of cmd.exe, which looks them up as programs.
var cmdShellOnlyBuiltins = map[string]bool{
	"export": true, "unset": true, "read": true, "local": true, "declare": true, "return": true,
	"wait": true, "alias": true, "test": true, "true": true, "false": true,
}

// cmdNameCollisions are Windows programs the gate has no faithful model of
// under that name, and that write: sort.exe takes /O FILE (the gate tables
// sort as read-only), expand.exe and replace.exe write their destination.
var cmdNameCollisions = map[string]bool{"sort": true, "expand": true, "replace": true}

// cmdRunnableExts are the extensions cmd.exe may run a program by, lower case:
// PATHEXT's defaults, and py, pyw, cpl and ps1, which installers commonly add
// to it. cmdRunnableExt adds the gate process's own PATHEXT.
var cmdRunnableExts = []string{"com", "exe", "bat", "cmd", "vbs", "vbe", "js", "jse", "wsf", "wsh", "msc",
	"py", "pyw", "cpl", "ps1"}

// cmdRunnableExt reports whether cmd.exe may run a file with this extension
// (lower case, no dot) as a program.
func cmdRunnableExt(ext string) bool {
	if ext == "" {
		return false
	}
	if slices.Contains(cmdRunnableExts, ext) {
		return true
	}
	for _, e := range strings.Split(os.Getenv("PATHEXT"), ";") {
		if strings.TrimPrefix(strings.ToLower(strings.TrimSpace(e)), ".") == ext {
			return true
		}
	}
	return false
}

// cmdRefusedChars are the characters a command string may not hold anywhere:
// cmd.exe's metacharacters, the double quote (see cmdStringUnfaithful), and
// those sh reads and cmd.exe passes through. See the comment at the top of
// this file.
const cmdRefusedChars = "\"^%!()\\'$`;#~*?[]{}@:"

// cmdString is what reading one clause as a cmd.exe invocation found.
type cmdString struct {
	// runs reports that the clause runs the cmd program at all. Every such
	// clause is this model's to judge: one it does not read is refused.
	runs bool
	// inner is the command string as the gate judges it: read the Windows way
	// (cmdWindowsPaths). Set when the clause has the modelled shape and the
	// string reads the same to cmd.exe as to this gate.
	inner string
	// written is the command string as written, which is what cmd.exe matches
	// against a file name when it keeps the outer quotes (no /S).
	written string
	// stripsQuotes reports /S: cmd.exe strips the outer quotes whatever they
	// hold.
	stripsQuotes bool
	// programs are the command words of the commands in the string that
	// cmd.exe looks up as programs (its built-ins it runs itself).
	programs []string
	// rule and reason refuse a clause that runs cmd in a way the gate cannot
	// read faithfully.
	rule   RuleID
	reason string
}

// readCmdString reads a clause as a cmd.exe invocation.
func readCmdString(clause string) cmdString {
	spans := scanShellWords(clause)
	words := make([]shellWord, len(spans))
	for i, sp := range spans {
		words[i] = sp.shellWord
	}
	at := cmdProgramAt(words, spans)
	if at < 0 {
		return cmdString{}
	}
	refuse := func(format string, args ...any) cmdString {
		return cmdString{runs: true, rule: RuleCommandOperandUnverifiable, reason: fmt.Sprintf(format, args...) +
			" The gate models cmd.exe only as `cmd [/S] [/D] /C '<command>'`: the first word of the command, " +
			"then /S or /D, then /C, then one command string; every other way of running cmd is refused."}
	}
	if at != 0 || !strings.EqualFold(words[0].text, "cmd") && !strings.EqualFold(words[0].text, "cmd.exe") {
		return refuse("`%s` runs cmd.exe behind an assignment, a redirection, a wrapper, a path or another spelling "+
			"of its name, so what runs it, and how, is not the modelled invocation.", words[at].text)
	}
	for _, w := range words {
		if w.expands {
			return refuse("`%s` is expanded by the shell, so what cmd.exe is handed cannot be read from the line.", w.text)
		}
	}
	i := 1
	stripsQuotes := false
	for i < len(words) && (strings.EqualFold(words[i].text, "/s") || strings.EqualFold(words[i].text, "/d")) {
		stripsQuotes = stripsQuotes || strings.EqualFold(words[i].text, "/s")
		i++
	}
	if i >= len(words) || !strings.EqualFold(words[i].text, "/c") {
		switchWord := "nothing"
		if i < len(words) {
			switchWord = "`" + words[i].text + "`"
		}
		return refuse("cmd.exe is handed %s where only /S and /D, then /C, are modelled: with no /C it reads "+
			"commands from its input, which the line does not show; /K keeps it reading them; /R is /C under "+
			"another name; and every other switch changes how it reads the string.", switchWord)
	}
	if n := len(words) - i - 1; n != 1 {
		return refuse("cmd.exe is handed %d words after /C, and it joins them into one command string under rules "+
			"the gate does not model.", n)
	}
	written := words[i+1].text
	if rule, reason := cmdStringUnfaithful(written); reason != "" {
		return cmdString{runs: true, rule: rule, reason: reason}
	}
	inner, reason := cmdWindowsPaths(written)
	if reason != "" {
		return cmdString{runs: true, rule: RuleCommandReparse, reason: reason}
	}
	pipelines := cmdPipelines(inner)
	var flat []string
	for _, pipeline := range pipelines {
		flat = append(flat, pipeline...)
	}
	if !slices.Equal(flat, SplitCommandChain(inner)) {
		return cmdString{runs: true, rule: RuleCommandReparse, reason: "`cmd /C` holds a string whose pipelines " +
			"the gate reads differently from its commands, so it cannot tell which run at once."}
	}
	var programs []string
	wrote := ""
	for _, pipeline := range pipelines {
		names := make([]string, len(pipeline))
		writes := make([]bool, len(pipeline))
		for k, segment := range pipeline {
			segmentWords := shellWords(segment)
			if len(segmentWords) == 0 {
				return cmdString{runs: true, rule: RuleCommandReparse, reason: "`cmd /C` holds an empty command."}
			}
			names[k] = segmentWords[0].text
			writes[k] = cmdSegmentMayWrite(segment, names[k])
		}
		for k, segment := range pipeline {
			if cmdModelledBuiltins[names[k]] {
				continue
			}
			// cmd.exe looks the program up when it starts this command, in a
			// directory an earlier command, or one running beside it in the
			// same pipeline, may have written to. What that command wrote is
			// not always a name the gate can read (cp to a directory, an
			// archive, a checkout, a program it does not model), so any
			// possible write before or beside a lookup is refused.
			writer := wrote
			for m := range pipeline {
				if writer == "" && m != k && writes[m] {
					writer = pipeline[m]
				}
			}
			if writer != "" {
				return cmdString{runs: true, rule: RuleCommandOperandUnverifiable, reason: "`cmd /C` runs `" +
					clipForReason(segment) + "` after or beside `" + clipForReason(writer) + "`, which may write " +
					"files the gate cannot all name, and cmd.exe looks `" + names[k] + "` up in its working " +
					"directory before PATH, so what runs may be a file that command wrote. Run the steps as " +
					"separate commands."}
			}
			programs = append(programs, names[k])
		}
		for m := range pipeline {
			if wrote == "" && writes[m] {
				wrote = pipeline[m]
			}
		}
	}
	cs := cmdString{runs: true, inner: inner, written: written, stripsQuotes: stripsQuotes, programs: programs}
	if reason := cmdWritesProgram(inner, programs); reason != "" {
		return cmdString{runs: true, rule: RuleCommandOperandUnverifiable, reason: reason}
	}
	return cs
}

// cmdLaunchers are Windows programs that run the program named after them,
// under an option grammar the gate does not model.
var cmdLaunchers = map[string]bool{"conhost": true, "runas": true, "psexec": true, "psexec64": true, "wt": true,
	"gsudo": true, "sudo": true}

// cmdExecWords are find's options that run the next word as a program.
var cmdExecWords = map[string]bool{"-exec": true, "-execdir": true, "-ok": true, "-okdir": true}

// cmdProgramAt returns the index of the word that runs cmd.exe in a clause, or
// -1: the command word, or the program a wrapper, launcher or find -exec runs
// (`xargs -0 cmd`, `nice -n 5 cmd`, `-execdir cmd`, `conhost cmd`). Only the
// program a wrapper runs is checked, past its options and their values, not
// its arguments: `xargs grep cmd` runs grep.
func cmdProgramAt(words []shellWord, spans []shellWordSpan) int {
	runsCmd := func(i int) bool {
		return isCmdProgram(words[i].text) || isCmdProgram(strings.NewReplacer(`"`, "", "'", "").Replace(spans[i].raw))
	}
	peel := peelCommand(words)
	if peel.at >= 0 && runsCmd(peel.at) {
		return peel.at
	}
	// Options the peel could not read, or a command the shell computes:
	// which word is the program cannot be told, so any cmd word counts.
	if peel.unknown != "" || peel.computed != "" {
		return cmdWordFrom(words, 0, runsCmd)
	}
	if at := cmdBehindWrapper(words, spans, peel.at, runsCmd, 0); at >= 0 {
		return at
	}
	// Behind a wrapper with a quoted name any cmd word counts: what cmd.exe and
	// sh make of the quotes differs.
	if peel.quoted >= 0 {
		if at := cmdWordFrom(words, peel.quoted+1, runsCmd); at >= 0 {
			return at
		}
	}
	for i, w := range words {
		if cmdExecWords[w.text] {
			if at := cmdBehindWrapper(words, spans, i+1, runsCmd, 0); at >= 0 {
				return at
			}
		}
	}
	return -1
}

// cmdBehindWrapper follows the program at words[i] through the wrappers and
// launchers it names to the program they run, and returns it if it is cmd.
func cmdBehindWrapper(words []shellWord, spans []shellWordSpan, i int, runsCmd func(int) bool, depth int) int {
	if i < 0 || i >= len(words) {
		return -1
	}
	if depth > 8 {
		return cmdWordFrom(words, i, runsCmd)
	}
	if runsCmd(i) {
		return i
	}
	base0 := strings.TrimSuffix(cmdWindowsProgramName(words[i].text), ".exe")
	base1 := strings.TrimSuffix(cmdWindowsProgramName(strings.NewReplacer(`"`, "", "'", "").Replace(spans[i].raw)), ".exe")
	bases := []string{base0}
	if base1 != base0 {
		bases = append(bases, base1)
	}
	for _, base := range bases {
		_, specified := wrapperSpecs[base]
		switch {
		case base == "xargs":
			if at := cmdBehindWrapper(words, spans, skipXargsOptions(words, i+1), runsCmd, depth+1); at >= 0 {
				return at
			}
		case specified && !cmdLaunchers[base]:
			peel := peelCommand(words[i:])
			if peel.unknown != "" || peel.computed != "" || peel.at == 0 {
				if at := cmdWordFrom(words, i+1, runsCmd); at >= 0 {
					return at
				}
				continue
			}
			if peel.at > 0 {
				if at := cmdBehindWrapper(words, spans, i+peel.at, runsCmd, depth+1); at >= 0 {
					return at
				}
			}
		case cmdLaunchers[base] || commandWrappers[base]:
			// A launcher or a wrapper with no option table: which later word is
			// the program cannot be told, so any cmd word counts.
			if at := cmdWordFrom(words, i+1, runsCmd); at >= 0 {
				return at
			}
		}
	}
	return -1
}

// cmdWordFrom returns the first word from index from that names cmd, or -1.
func cmdWordFrom(words []shellWord, from int, runsCmd func(int) bool) int {
	for j := from; j < len(words); j++ {
		if runsCmd(j) {
			return j
		}
	}
	return -1
}

// skipXargsOptions returns the index of the program xargs runs, past its
// options and their values (the option table xargsWrites reads).
func skipXargsOptions(words []shellWord, j int) int {
	for ; j < len(words); j++ {
		text := words[j].text
		switch {
		case text == "--":
			return j + 1
		case strings.HasPrefix(text, "--"):
			name, _, hasValue := strings.Cut(text[2:], "=")
			if containsString(xargsValueLong, name) && !hasValue {
				j++
			}
		case strings.HasPrefix(text, "-") && text != "-":
			for c := 1; c < len(text); c++ {
				if strings.IndexByte(xargsValueShort, text[c]) >= 0 {
					if c == len(text)-1 {
						j++
					}
					break
				}
			}
		default:
			return j
		}
	}
	return j
}

// cmdWindowsProgramName normalizes a program name the way Windows resolves it:
// in lower case, behind any path or drive prefix, and with trailing dots,
// trailing spaces, and the ::$DATA stream suffix dropped.
func cmdWindowsProgramName(word string) string {
	s := strings.ToLower(strings.ReplaceAll(word, `\`, "/"))
	if i := strings.LastIndexByte(s, '/'); i >= 0 {
		s = s[i+1:]
	}
	for {
		trimmed := strings.TrimSuffix(strings.TrimRight(s, ". "), "::$data")
		if trimmed == s {
			break
		}
		s = trimmed
	}
	if i := strings.LastIndexByte(s, ':'); i >= 0 {
		s = strings.TrimRight(s[i+1:], ". ")
	}
	return s
}

// isCmdProgram reports whether a word names cmd.exe the way Windows resolves a
// program name: in any case, behind any path or drive prefix, and with the
// trailing dots and spaces and the ::$DATA stream suffix Windows drops.
func isCmdProgram(word string) bool {
	s := cmdWindowsProgramName(word)
	return s == "cmd" || s == "cmd.exe"
}

// cmdStringUnfaithful reports why cmd.exe would read a command string other
// than as this gate reads it, or "" when the two readings agree.
//
// A double quote is refused outright. cmd.exe toggles quoting at each one, but
// the spawner that hands it the string (Rust std, libuv, Go) writes an inner "
// as \", and the target program's C runtime reads that as a literal quote, so
// a quoted span reaches the program split at its spaces: `cp "a -t ../x c" f`
// hands cp a -t ../x.
func cmdStringUnfaithful(s string) (RuleID, string) {
	reparse := func(format string, args ...any) (RuleID, string) {
		return RuleCommandReparse, "`cmd /C` re-parses its command string as cmd.exe code, and this one " +
			fmt.Sprintf(format, args...) + ", which the gate cannot read the way cmd.exe and the programs it " +
			"runs do. Use a string of plain words joined by &, &&, | or ||, or run the commands without cmd /C."
	}
	if strings.TrimSpace(s) == "" {
		return reparse("is empty")
	}
	var segments []string
	start := 0
	for i := 0; i < len(s); i++ {
		c := s[i]
		switch {
		case c == '\t':
		case c < 0x20 || c > 0x7e:
			return reparse("holds a control or non-ASCII character (%#x)", c)
		case c == ',' || c == '=':
			// A bare program name may resolve to a .cmd or .bat script, whose
			// parameters split at , and = as well as at spaces, so `tool a,../x`
			// would hand it ../x as an argument of its own while the gate judged
			// one word.
			return reparse("holds `%c`, where a batch script splits its arguments and sh does not", c)
		case strings.IndexByte(cmdRefusedChars, c) >= 0:
			return reparse("holds `%c`", c)
		}
		switch c {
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

// cmdWindowsPaths rewrites every word of a command string that passed
// cmdStringUnfaithful the way Windows resolves it as a path: the trailing dots
// of each segment dropped (`.git./hooks` is `.git/hooks`, `.env.` is `.env`).
// The string holds no quote, so a word holds no space. A segment of three or
// more dots is refused, since what Windows makes of it is not one answer. Case
// needs no rewriting: the path rules already match without regard to it.
func cmdWindowsPaths(s string) (string, string) {
	var b strings.Builder
	start := -1
	for i := 0; i <= len(s); i++ {
		if i < len(s) && strings.IndexByte(" \t&|<>", s[i]) < 0 {
			if start < 0 {
				start = i
			}
			continue
		}
		if start >= 0 {
			parts := strings.Split(s[start:i], "/")
			for k, part := range parts {
				if part != "" && strings.Trim(part, ".") == "" {
					// A last segment of exactly "..." is a package pattern
					// (`go build ./...`); Windows would resolve it to the
					// directory it hangs from, which is what the path rules
					// judge it as (protectedOperand).
					if part == "..." && k == len(parts)-1 && k > 0 {
						continue
					}
					if len(part) > 2 {
						return "", "`cmd /C` names a path segment of only dots (`" + part + "`), which Windows " +
							"resolves under rules the gate does not model. Spell the path out."
					}
					continue
				}
				parts[k] = strings.TrimRight(part, ".")
			}
			b.WriteString(strings.Join(parts, "/"))
			start = -1
		}
		if i < len(s) {
			b.WriteByte(s[i])
		}
	}
	return b.String(), ""
}

// cmdWritesProgram reports a file the command string writes that cmd.exe could
// then run in place of a program: one with a runnable extension (cmdRunnableExt),
// or one named exactly like a command in the string. cmd.exe looks in the
// current directory before PATH, so `echo … > git.cmd & git status` runs what
// it wrote.
func cmdWritesProgram(inner string, programs []string) string {
	set, err := RedirectWrites(inner)
	if err != nil || set.Opaque {
		return "`cmd /C` writes files the gate cannot name, any of which cmd.exe could run in place of a program."
	}
	targets := set.Targets
	for _, sib := range set.SiblingWrites {
		targets = append(targets, sib.Targets...)
	}
	for _, target := range targets {
		name := strings.ToLower(target)
		if k := strings.LastIndexByte(name, '/'); k >= 0 {
			name = name[k+1:]
		}
		full, _, ext := cmdFileName(name)
		if cmdRunnableExt(ext) || slices.Contains(programs, full) {
			return "`cmd /C` writes `" + target + "`, a file cmd.exe would run in place of a program, since it " +
				"looks in the current directory before PATH. Write the file with the editing tools, and do not run it from cmd /C."
		}
	}
	return ""
}

// cmdPipelines splits a command string that passed cmdStringUnfaithful into
// its pipelines (the parts joined by &, && and ||) and each pipeline into its
// commands (joined by |), whose programs cmd.exe starts at once.
func cmdPipelines(s string) [][]string {
	var pipelines [][]string
	var current []string
	start := 0
	for i := 0; i < len(s); i++ {
		switch {
		case s[i] == '&' && i > 0 && s[i-1] == '>':
			// N>&M duplicates a descriptor.
		case s[i] == '&' || s[i] == '|' && i+1 < len(s) && s[i+1] == '|':
			current = append(current, strings.TrimSpace(s[start:i]))
			pipelines = append(pipelines, current)
			current = nil
			if i+1 < len(s) && s[i+1] == s[i] {
				i++
			}
			start = i + 1
		case s[i] == '|':
			current = append(current, strings.TrimSpace(s[start:i]))
			start = i + 1
		}
	}
	return append(pipelines, append(current, strings.TrimSpace(s[start:])))
}

// cmdSegmentMayWrite reports whether one command of a command string may
// write a file: it names a target, writes one the gate cannot name (opaque,
// unjudgeable, unjudged, a sibling worktree), or runs a program the gate does
// not know to write nothing (anything but its read-only and inert programs).
func cmdSegmentMayWrite(segment, name string) bool {
	if !readsOnlyCommands[name] && !inertCommands[name] && !cmdModelledBuiltins[name] {
		return true
	}
	set, err := RedirectWrites(segment)
	return err != nil || set.Opaque || len(set.Targets) > 0 || len(set.Unjudgeable) > 0 ||
		set.Unjudged != "" || len(set.SiblingWrites) > 0
}

// cmdFileName is a file name as cmd.exe matches it against a program: lower
// case with its trailing dots and spaces dropped, then split at its last dot.
func cmdFileName(name string) (full, stem, ext string) {
	full = strings.TrimRight(strings.ToLower(name), ". ")
	stem = full
	if k := strings.LastIndexByte(full, '.'); k > 0 {
		stem, ext = full[:k], full[k+1:]
	}
	return full, stem, ext
}

// cmdRunsAs reports whether cmd.exe, looking up program, may run a file of this
// name: the program's own name, or its name with a runnable extension.
func cmdRunsAs(name, program string) bool {
	full, stem, ext := cmdFileName(name)
	return full == program || stem == program && cmdRunnableExt(ext)
}

// cmdPlantedProgram reports a file in the working directory that cmd.exe would
// run in place of the program the gate judged: `<command>.<ext>` for a command
// in the string (cmd.exe looks there before PATH), and, without /S, a file
// named like the whole string when it holds a space and no operator (cmd.exe
// then keeps the outer quotes and runs that file). One ReadDir of root. With no
// root, or one that cannot be read, nothing was checked, and that is refused
// when the string looks a program up or may keep its quotes.
//
// Contract: the directory checked is the gate's root, so this holds only when
// cmd.exe runs with its working directory at that root. GitPulse runs a
// worktree's setup command in the worktree and asks the gate with that
// worktree as the root; a host that runs cmd elsewhere is not covered.
func cmdPlantedProgram(root string, cs cmdString) string {
	keepsQuotes := !cs.stripsQuotes && strings.ContainsAny(cs.written, " \t") && !strings.ContainsAny(cs.written, "&|<>")
	if len(cs.programs) == 0 && !keepsQuotes {
		return ""
	}
	if root == "" {
		return "`cmd /C` runs programs cmd.exe looks up in its working directory first, and the gate was given " +
			"no working directory to check for a file planted there."
	}
	entries, err := os.ReadDir(root)
	if err != nil {
		return fmt.Sprintf("`cmd /C` runs programs cmd.exe looks up in its working directory first, and the "+
			"gate could not read that directory (%v) to check for a file planted there.", err)
	}
	names := make([]string, 0, len(entries))
	for _, e := range entries {
		names = append(names, e.Name())
	}
	plantedFor := func(program string) string {
		for _, name := range names {
			if cmdRunsAs(name, program) {
				return name
			}
		}
		return ""
	}
	for _, program := range cs.programs {
		if file := plantedFor(program); file != "" {
			return "`cmd /C` runs `" + program + "`, and the working directory holds `" + file + "`, which " +
				"cmd.exe may run in its place: it looks there before PATH."
		}
	}
	if keepsQuotes {
		trimmed := strings.TrimSpace(cs.written)
		if strings.Contains(trimmed, "/") {
			if reason := cmdPlantedSubdir(root, entries, cs.written, trimmed); reason != "" {
				return reason
			}
		} else {
			whole, _, _ := cmdFileName(trimmed)
			if file := plantedFor(whole); file != "" {
				return "`cmd /C` is handed `" + cs.written + "` without /S, and the working directory holds `" + file +
					"`: cmd.exe keeps the outer quotes when the whole string names a program, and runs that file."
			}
		}
	}
	return ""
}

// cmdSegmentName normalizes a directory or file segment the way Windows
// matches it: lower case with trailing dots and spaces stripped.
func cmdSegmentName(name string) string {
	return strings.TrimRight(strings.ToLower(name), ". ")
}

// cmdPlantedSubdir checks whether a slash-separated path kept whole by cmd.exe
// (when /S is absent) resolves to a planted runnable file under root, walking
// directory segments case-insensitively with trailing dots and spaces stripped.
func cmdPlantedSubdir(root string, rootEntries []os.DirEntry, written, trimmed string) string {
	parts := strings.Split(trimmed, "/")
	if parts[0] == "" {
		return "`cmd /C` is handed `" + written + "` without /S, and its path escapes the working directory, " +
			"so the gate cannot verify whether a planted file exists there."
	}
	for _, part := range parts {
		if strings.TrimRight(part, " ") == ".." {
			return "`cmd /C` is handed `" + written + "` without /S, and its path escapes the working directory, " +
				"so the gate cannot verify whether a planted file exists there."
		}
	}
	fileSeg := parts[len(parts)-1]
	if fileSeg == "" || strings.TrimRight(fileSeg, " ") == "." {
		return ""
	}
	targetFile, _, _ := cmdFileName(fileSeg)
	if targetFile == "" {
		return ""
	}
	var dirSegs []string
	for _, part := range parts[:len(parts)-1] {
		if part == "" || strings.TrimRight(part, " ") == "." {
			continue
		}
		dirSegs = append(dirSegs, part)
	}

	type dirState struct {
		path    string
		entries []os.DirEntry
	}
	current := []dirState{{path: root, entries: rootEntries}}
	realRoot := ""
	ensureRealRoot := func() (string, string) {
		if realRoot != "" {
			return realRoot, ""
		}
		resolved, err := filepath.EvalSymlinks(root)
		if err != nil {
			return "", fmt.Sprintf("`cmd /C` is handed `%s` without /S, and the gate could not resolve the "+
				"working directory (%v) to check for a planted file.", written, err)
		}
		realRoot = resolved
		return realRoot, ""
	}

	for _, seg := range dirSegs {
		want := cmdSegmentName(seg)
		var next []dirState
		for _, cur := range current {
			for _, e := range cur.entries {
				if cmdSegmentName(e.Name()) != want {
					continue
				}
				isSymlink := e.Type()&os.ModeSymlink != 0
				if !e.IsDir() && !isSymlink {
					continue
				}
				rr, reason := ensureRealRoot()
				if reason != "" {
					return reason
				}
				cand := filepath.Join(cur.path, e.Name())
				resolved, err := filepath.EvalSymlinks(cand)
				if err != nil {
					return fmt.Sprintf("`cmd /C` is handed `%s` without /S, and the gate could not resolve "+
						"directory `%s` (%v) to check for a planted file.", written, e.Name(), err)
				}
				if resolved != rr && !strings.HasPrefix(resolved, rr+string(filepath.Separator)) {
					return "`cmd /C` is handed `" + written + "` without /S, and `" + e.Name() + "` escapes the " +
						"working directory, so the gate cannot verify whether a planted file exists there."
				}
				if isSymlink {
					info, err := os.Stat(resolved)
					if err != nil {
						return fmt.Sprintf("`cmd /C` is handed `%s` without /S, and the gate could not inspect "+
							"directory `%s` (%v) to check for a planted file.", written, e.Name(), err)
					}
					if !info.IsDir() {
						continue
					}
				}
				subEntries, err := os.ReadDir(cand)
				if err != nil {
					return fmt.Sprintf("`cmd /C` is handed `%s` without /S, and the gate could not read "+
						"directory `%s` (%v) to check for a planted file.", written, e.Name(), err)
				}
				next = append(next, dirState{path: cand, entries: subEntries})
			}
		}
		current = next
		if len(current) == 0 {
			return ""
		}
	}

	for _, cur := range current {
		for _, e := range cur.entries {
			if cmdRunsAs(e.Name(), targetFile) {
				fullPath := filepath.Join(cur.path, e.Name())
				display := e.Name()
				if rel, err := filepath.Rel(root, fullPath); err == nil {
					display = filepath.ToSlash(rel)
				}
				return "`cmd /C` is handed `" + written + "` without /S, and the working directory holds `" + display +
					"`: cmd.exe keeps the outer quotes when the whole string names a program, and runs that file."
			}
		}
	}
	return ""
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
	base, _, _ := strings.Cut(strings.ToLower(name), ".")
	if base == "cmd" {
		return RuleCommandReparse, "`cmd /C` runs `" + clipForReason(segment) + "`, a second cmd.exe, " +
			"whose own command string the gate does not read. Run the commands directly."
	}
	if base == "powershell" || base == "pwsh" {
		return RuleCommandReparse, "`cmd /C` runs `" + clipForReason(segment) + "`, a PowerShell command " +
			"whose own script or encoded payload the gate does not read. Run the commands directly."
	}
	if !cmdWordShape(name) {
		return unmodelled("its command word `%s` is not a bare lower-case name of letters, digits, `_` and `-`: "+
			"cmd.exe finds programs without regard to case, reads `cd..` and `echo.` as its built-ins, and the "+
			"gate knows what a program writes by its bare name (`cp`, not `cp.exe`), so name the program that way", name)
	}
	switch {
	case cmdModelledBuiltins[name]:
		return "", ""
	case cmdShellOnlyBuiltins[name]:
		return unmodelled("`%s` is a builtin of sh, which the gate reads as inert, and cmd.exe looks it up as a "+
			"program on PATH instead; run the step without cmd /C", name)
	case cmdBuiltins[name]:
		return unmodelled("`%s` is a cmd.exe built-in, which the gate has no model of; run a program, "+
			"or run the step without cmd /C", name)
	case cmdNameCollisions[name]:
		return unmodelled("`%s` is a Windows program that writes files the gate's program of that name does not; "+
			"run the step without cmd /C", name)
	case name == "git" || pathWritingCommands[name] || readsOnlyCommands[name] || inertCommands[name]:
		return "", ""
	default:
		return unmodelled("`%s` is not a modelled program for cmd /C, so the gate cannot verify what files it "+
			"writes; run `%s` directly without cmd /C", name, name)
	}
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
	planted := ""
	if cs.reason == "" {
		planted = cmdPlantedProgram(g.Root, cs)
	}
	switch {
	case cs.reason != "":
		f.noteUnreadable(g.noteHardRules(deny(cs.rule, cs.reason, normalized, taskID)))
	case planted != "":
		// Not an unreadable rule, so no plane attaches the marker a host
		// softens on, whether or not it can repeat this check (a plane that
		// judges writes without the root cannot). command.engine_unavailable
		// is the hard command rule for "a judgement the gate depends on could
		// not be made": here, which program cmd.exe runs. A rule of its own
		// would be an additive change to contracts/verdict.schema.json, which
		// GitPulse and Manvi vendor and check, so it waits for a coordinated
		// change in all three.
		return g.noteHardRules(deny(RuleCommandEngineUnavailable, planted, normalized, taskID))
	case depth >= maxSubstitutionDepth:
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandReparse,
			"`cmd /C` nested beyond the analysis limit is not allowed; run the inner commands separately.",
			normalized, taskID)))
	default:
		// The string is judged as Windows reads its paths and as written, and
		// the more important verdict stands: reading it the Windows way may
		// only add refusals, never clear one the written form drew.
		d := g.evaluate(cs.inner, task, depth+1)
		if cs.written != cs.inner {
			if both, refused := mostImportant([]Decision{d, g.evaluate(cs.written, task, depth+1)}); refused {
				d = both
			}
		}
		if d.Action == Deny {
			d.Reason = fmt.Sprintf("`cmd /C` runs `%s`, which was denied: %s", clipForReason(cs.written), d.Reason)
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
// A run of cmd the gate cannot read writes files nobody named, so the line is
// opaque, with the reason the ladder gives for refusing it; so is one that
// would run a program planted in the root, when the scan knows the root.
func (s *redirectScan) descendCmdStrings(command string) error {
	for _, clause := range SplitCommandChain(command) {
		cs := readCmdString(clause)
		reason := cs.reason
		if cs.runs && reason == "" && s.root != "" {
			reason = cmdPlantedProgram(s.root, cs)
		}
		switch {
		case !cs.runs:
		case reason != "":
			s.opaque = true
			if s.opaqueReason == "" {
				s.opaqueReason = "This command runs cmd.exe in a way the gate cannot read, so the files it " +
					"writes were not judged: " + reason
			}
		default:
			// Both readings' writes are the line's: the Windows one is the file
			// that is opened, the written one what the gate refused before.
			if err := s.descend(cs.inner); err != nil {
				return err
			}
			if cs.written != cs.inner {
				if err := s.descend(cs.written); err != nil {
					return err
				}
			}
		}
	}
	return nil
}

// NamesCmdProgram reports whether a command line runs the cmd program in any
// clause: a word in command position, spelled any way Windows resolves to it
// (see isCmdProgram). A host that attaches DegradedUnreadableOnly to a refusal
// asks it of the full line.
//
// Command position is what cmdProgramAt reads: the first word of each clause
// (after &&, ||, ;, |, & and newlines), the program a wrapper, launcher or find
// -exec runs past its options, and the same inside every live $( ) and
// backtick span. An argument never counts, so `go vet ./cmd` does not name cmd
// and keeps the marker. A wrapper whose options the gate cannot step over, or a
// command the shell computes, falls back to any word, as cmdProgramAt does.
func NamesCmdProgram(line string) bool { return namesCmdProgram(line) }

// namesCmdProgram is NamesCmdProgram.
func namesCmdProgram(line string) bool {
	return namesCmdProgramAt(line, 0) || namesCmdProgramAt(withProgramsNamed(line), 0)
}

// namesCmdProgramAt is namesCmdProgram at a substitution nesting depth. A span
// nested past maxSubstitutionDepth, or one the scanner cannot close, answers
// true: a backstop that cannot read the line withholds the marker.
func namesCmdProgramAt(line string, depth int) bool {
	if depth > maxSubstitutionDepth {
		return true
	}
	for _, clause := range SplitCommandChain(line) {
		spans := scanShellWords(clause)
		words := make([]shellWord, len(spans))
		for i, sp := range spans {
			words[i] = sp.shellWord
		}
		if cmdProgramAt(words, spans) >= 0 {
			return true
		}
	}
	subs, err := liveSubstitutions(line)
	if err != nil {
		return true
	}
	for _, sub := range subs {
		if namesCmdProgramAt(sub, depth+1) {
			return true
		}
	}
	return false
}
