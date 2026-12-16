package policy

import (
	"path"
	"strings"
	"unicode/utf8"
)

// The commands only the harness may run. See RuleCommandHarnessOnly.
//
// Judged word by word rather than by pattern, because the shell decides what
// a word becomes and a pattern over the text does not: `review {record,}`,
// `review $'record'`, `review rec?rd`, `review "$(echo record)"` and
// `review\<newline> record` all run `review record`, and none of them
// contains it. So the rule is an allowlist over what follows the binary, not
// a denylist of one spelling:
//
//   - where a command runs the host binary (dev, devcouncil, any path to
//     them, any letter case — macOS filesystems ignore it), the word after it
//     must be a literal subcommand; after `review`, it must be one of the read
//     subcommands (subject, list) or a help flag;
//   - where a command runs dcstore, no later word may be one the shell
//     expands, and none may be review-append or serve (whose requests arrive
//     on stdin, where no word of the line shows them).
//
// "Where a command runs" is command position: the first word of a command,
// past NAME=value assignments and past wrappers that run their argument
// (`env`, `nice -n 5`, `xargs`, `sudo`, `timeout 5`, `find … -exec`, …). An
// argument that merely names the binary — `rg dcstore`, `npm run dev $ARGS` —
// is not a command. A quoted argument is read as command lines of its own
// when something before it may run one: a shell or runner, a program named
// by a variable (`$SHELL -c '…'`), or a code flag (`-c`, `-lc`, `-e`,
// `--command`, `--eval`); inside it, `;`, `&`, `|` and newlines separate
// commands and code punctuation separates words, so an interpreter's
// `os.system('devcouncil review record')` is read too. A word the shell would
// expand is one shellWords marks `expands`: an expansion character outside
// single quotes. What the rule cannot see is code it never reads — a script
// file — the boundary every rung that reads the line shares; an allowlist
// that admits such programs admits whatever they do.
var reviewReadSubcommands = map[string]bool{
	"subject": true, "list": true, "-h": true, "--help": true, "help": true,
}

// commandRunners hand an argument to a shell as a command line.
var commandRunners = map[string]bool{
	"sh": true, "bash": true, "zsh": true, "dash": true, "ksh": true, "fish": true, "busybox": true,
	"sudo": true, "su": true, "doas": true, "runuser": true, "watch": true, "script": true,
	"parallel": true, "env": true, "nohup": true, "setsid": true,
}

// commandWrappers run the command that follows them (after their own
// options), so the word after them is in command position.
var commandWrappers = map[string]bool{
	"env": true, "nice": true, "ionice": true, "time": true, "command": true, "exec": true,
	"builtin": true, "nohup": true, "setsid": true, "sudo": true, "doas": true, "xargs": true,
	"timeout": true, "stdbuf": true, "flock": true, "chronic": true, "caffeinate": true,
	"watch": true, "parallel": true, "-exec": true, "-execdir": true, "-ok": true, "-okdir": true,
	"chrt": true, "taskset": true, "unbuffer": true, "time.exe": true,
}

// wrapperSpec says how to step over one program wrapper's own options to the
// command it runs. A wrapper in commandWrappers without a spec (xargs, flock,
// watch, find -exec …) is classified only: its operand grammar is not one
// option table, and every word after it stays a candidate.
type wrapperSpec struct {
	// value and flags are short option letters that do and do not take a
	// value (attached, or the next word). digits allows nice's legacy -N.
	value, flags string
	digits       bool
	// long maps a long option to whether it takes a value in the next word
	// (--name=value always carries its own).
	long map[string]bool
	// operands are the words after the options that belong to the wrapper
	// (timeout's duration).
	operands int
	// assigns steps over NAME=value words (env, sudo).
	assigns bool
	// noRun lists short options after which nothing is run (command -v).
	noRun string
	// The options below are spelled with their dashes ("-C", "--chdir") and
	// must also be described by value/long. chdir options move where the
	// wrapped command's relative paths resolve (refused like cd); writes
	// options name a file the wrapper itself writes (time -o); edit options
	// make the wrapper an editor of its operands (sudo -e is sudoedit);
	// split options carry a command line the wrapper parses itself
	// (env -S).
	chdir, writes, edit, split []string
}

// wrapperSpecs is the option table of the wrappers argumentCommandWord peels.
// Its keys are a subset of commandWrappers. A wrapper option missing here is
// not guessed at: see peelCommand.
var wrapperSpecs = map[string]wrapperSpec{
	"command": {flags: "p", noRun: "vV"},
	"builtin": {},
	"exec":    {value: "a", flags: "cl"},
	"nohup":   {},
	"time": {value: "fo", flags: "pvalqV", writes: []string{"-o", "--output"},
		long: map[string]bool{"format": true, "output": true, "portability": false, "append": false, "verbose": false, "quiet": false}},
	"env": {value: "uCPS", flags: "i0v", assigns: true, chdir: []string{"-C", "--chdir"}, split: []string{"-S", "--split-string"},
		long: map[string]bool{"ignore-environment": false, "null": false, "unset": true, "chdir": true, "debug": false, "split-string": true}},
	"sudo": {value: "ugCDhprRtTUc", flags: "EHnSbkKAPBvlLsie", assigns: true, chdir: []string{"-D", "--chdir", "-R", "--chroot"},
		edit: []string{"-e", "--edit"}, long: map[string]bool{
			"user": true, "group": true, "chdir": true, "preserve-env": false, "set-home": false, "non-interactive": false,
			"stdin": false, "login": false, "shell": false, "background": false, "reset-timestamp": false,
			"remove-timestamp": false, "askpass": false, "close-from": true, "host": true, "prompt": true, "role": true,
			"type": true, "command-timeout": true, "other-user": true, "chroot": true, "login-class": true, "edit": false}},
	"doas":    {value: "uC", flags: "nsL"},
	"nice":    {value: "n", digits: true, long: map[string]bool{"adjustment": true}},
	"ionice":  {value: "cnpPu", flags: "ti", long: map[string]bool{"class": true, "classdata": true, "pid": true, "pgid": true, "uid": true, "ignore": false}},
	"timeout": {value: "sk", flags: "pvf", operands: 1, long: map[string]bool{"signal": true, "kill-after": true, "foreground": false, "preserve-status": false, "verbose": false}},
	"stdbuf":  {value: "ioe", long: map[string]bool{"input": true, "output": true, "error": true}},
	"setsid":  {flags: "cfwv", long: map[string]bool{"ctty": false, "fork": false, "wait": false, "verbose": false}},
}

// commandPeel is what stepping through a clause's wrappers found.
type commandPeel struct {
	// at is the index of the command word, or -1. With unknown set it is the
	// best guess readerBehindWrapper-style: the first later word naming a
	// program a rung knows (over-refusing is safe, skipping is not).
	at int
	// unknown is the first wrapper option wrapperSpecs does not describe.
	unknown string
	// computed is the word a wrapper runs when the shell computes it
	// (`nice *`, `timeout 5 "$@"`, `env $X .env`): which program runs, and so
	// which later words it reads or writes, cannot be told. at is then guessed
	// as it is for unknown.
	computed string
	// computedAt is the index of computed.
	computedAt int
	// chdir is a wrapper option that moves the working directory or root.
	chdir string
	// writes are files the wrappers themselves write (time -o FILE, sudo -e
	// FILE).
	writes []string
	// reparse is a command line a wrapper parses itself (env -S 'cat .env'),
	// with the words after it; the rungs judge it as a clause of its own.
	reparse     string
	reparseRest []shellWord
}

// reparseLine is the command line a wrapper that parses one itself runs: its
// own text, then the words after it, each quoted as one word.
func reparseLine(line string, rest []shellWord) string {
	var b strings.Builder
	b.WriteString(line)
	for _, w := range rest {
		b.WriteString(" '" + strings.ReplaceAll(w.text, "'", `'\''`) + "'")
	}
	return b.String()
}

func containsOption(set []string, key string) bool {
	for _, k := range set {
		if k == key {
			return true
		}
	}
	return false
}

// peelWrapper steps over the options of the wrapper at words[i] and returns
// the index of the command it runs, or -1 when nothing runs (the line ends, an
// option such as `command -v` says so, or p.unknown / p.reparse / an edit says
// the rest is not a command to peel to).
func peelWrapper(words []shellWord, i int, spec wrapperSpec, p *commandPeel) int {
	j := i + 1
	operands := spec.operands
	// note records what an option means; it returns false when the rest of
	// the line is not a command to peel to.
	note := func(key, value string, valueAt int) bool {
		switch {
		case containsOption(spec.chdir, key):
			if p.chdir == "" {
				p.chdir = key
			}
		case containsOption(spec.writes, key):
			p.writes = append(p.writes, value)
		case containsOption(spec.edit, key):
			for k := j + 1; k < len(words); k++ {
				if !strings.HasPrefix(words[k].text, "-") {
					p.writes = append(p.writes, words[k].text)
				}
			}
			return false
		case containsOption(spec.split, key):
			p.reparse = value
			if valueAt+1 < len(words) {
				p.reparseRest = words[valueAt+1:]
			}
			return false
		}
		return true
	}
	for ; j < len(words); j++ {
		text := words[j].text
		switch {
		case text == "--":
			j++
			goto afterOptions
		case spec.assigns && isAssignmentWord(text):
		case strings.HasPrefix(text, "--"):
			name, attached, hasValue := strings.Cut(text[2:], "=")
			takes, known := spec.long[name]
			if !known {
				p.unknown = text
				return -1
			}
			valueAt := j
			if takes && !hasValue {
				j++
				attached = ""
				if j < len(words) {
					attached = words[j].text
				}
				valueAt = j
			}
			if !note("--"+name, attached, valueAt) {
				return -1
			}
		case strings.HasPrefix(text, "-") && text != "-":
			cluster := text[1:]
			for c := 0; c < len(cluster); c++ {
				letter := cluster[c]
				key := "-" + string(letter)
				switch {
				case strings.IndexByte(spec.noRun, letter) >= 0:
					return -1
				case strings.IndexByte(spec.value, letter) >= 0:
					value, valueAt := cluster[c+1:], j
					if value == "" && j+1 < len(words) {
						j++
						value, valueAt = words[j].text, j
					}
					if !note(key, value, valueAt) {
						return -1
					}
					c = len(cluster)
				case strings.IndexByte(spec.flags, letter) >= 0:
					if !note(key, "", j) {
						return -1
					}
				case spec.digits && letter >= '0' && letter <= '9':
				default:
					p.unknown = text
					return -1
				}
			}
		case text == "-" && spec.assigns:
		default:
			goto afterOptions
		}
	}
afterOptions:
	for ; operands > 0 && j < len(words); operands-- {
		// An operand the shell computes (`timeout * …`) may be several
		// words, so the command after it cannot be found.
		if words[j].expands {
			p.computed, p.computedAt = words[j].text, j
			return -1
		}
		j++
	}
	if j >= len(words) {
		return -1
	}
	return j
}

// peelCommand finds the command word of one clause: assignments,
// redirections, reserved words and the wrappers of wrapperSpecs with their own
// options are stepped over, and what the options mean is reported.
func peelCommand(words []shellWord) commandPeel {
	p := commandPeel{at: -1}
	wrapped := false
	for i := 0; i < len(words); i++ {
		word := words[i]
		// A command word the shell computes behind a wrapper, quoted or not
		// (`nice "$@"`, `timeout 5 $X`), is not one the gate can name.
		if wrapped && word.expands {
			p.computed, p.computedAt = word.text, i
			p.at = guessCommandWord(words, i+1)
			return p
		}
		if word.quotedHead {
			p.at = i
			return p
		}
		if isAssignmentWord(word.text) || shellReservedPrefixes[word.text] {
			continue
		}
		if operand, isRedirect := redirectionPrefix(word.text); isRedirect {
			if operand {
				i++
			}
			continue
		}
		if spec, ok := wrapperSpecs[wrapperName(word.text)]; ok {
			next := peelWrapper(words, i, spec, &p)
			if next < 0 {
				if p.unknown != "" || p.computed != "" {
					p.at = guessCommandWord(words, i+1)
				}
				return p
			}
			i = next - 1
			wrapped = true
			continue
		}
		p.at = i
		return p
	}
	return p
}

// guessCommandWord is the command word of a clause whose wrapper options
// could not be read: the first word from `from` that names a program some rung
// models. It can only over-refuse; skipping the clause would not.
func guessCommandWord(words []shellWord, from int) int {
	for j := from; j < len(words); j++ {
		name := wrapperName(words[j].text)
		if pathWritingCommands[name] || fileReaders[name] || readsOnlyCommands[name] || isGitWord(words[j].text) ||
			name == "sort" || name == "uniq" || name == "perl" || name == "ruby" {
			return j
		}
		if _, ok := wrapperSpecs[name]; ok {
			return j
		}
	}
	return -1
}

// maxHarnessDepth bounds the recursion into quoted command lines.
const maxHarnessDepth = 4

// harnessOnlyViolation reports why a clause runs a command only the harness
// may run, or "" when it does not.
//
// The clause is read twice: as the shell splits it, and with every backslash
// read as a path separator, because shellWords consumes a backslash as an
// escape and an unquoted Windows path (`C:\bin\devcouncil.exe`) would lose
// the separators that make it a path to the host.
func harnessOnlyViolation(clause string) string {
	return harnessOnlyViolationOf(newClauseSegments(clause))
}

// harnessOnlyViolationOf is harnessOnlyViolation over a clause whose words
// another rule may already have read (clauseSegments).
func harnessOnlyViolationOf(c *clauseSegments) string {
	if reason := harnessOnlyInSegments(c.words(), 0); reason != "" {
		return reason
	}
	if c.hasBackslash() {
		return harnessOnlyInSegments(c.slashedWords(), 0)
	}
	return ""
}

func harnessOnlyIn(text string, depth int) string {
	return harnessOnlyInSegments(commandSegmentWords(text), depth)
}

func harnessOnlyInSegments(segments [][]shellWord, depth int) string {
	for _, words := range segments {
		if reason := harnessOnlyInCommand(words, depth); reason != "" {
			return reason
		}
	}
	return ""
}

func harnessOnlyInCommand(words []shellWord, depth int) string {
	commandPosition, wrapped := true, false
	runner := false
	for i, word := range words {
		base := strings.ToLower(path.Base(strings.ReplaceAll(strings.TrimLeft(word.text, "({"), `\`, "/")))
		// Inside a quoted command line (depth > 0) the binary is looked for in
		// every position: that text may be code in another language
		// (`os.system('devcouncil …')`) or a shell line flattened by codeWords,
		// where command position cannot be read. At the top level only
		// command position counts, so `rg dcstore` is not a run of dcstore.
		if commandPosition || wrapped || depth > 0 {
			switch binaryOf(word.text) {
			case "host":
				if reason := hostReviewWrite(words[i+1:]); reason != "" {
					return reason
				}
			case "store":
				if reason := storeReviewWrite(words[i+1:]); reason != "" {
					return reason
				}
			}
		}
		// A quoted argument is read as command lines when something before it
		// may run one and the argument contains whitespace, operators,
		// expansion tokens, code punctuation, or escape sequences.
		if i > 0 && (words[0].expands || codeFlag(words[i-1].text)) {
			runner = true
		}
		if runner && strings.ContainsAny(word.text, " \t\n\r;&|${}(),[]'\"`\\") {
			if depth >= maxHarnessDepth {
				return "a command line nested more than four levels deep cannot be read to the end, so " +
					"whether it records a review — which only the harness may — cannot be told."
			}
			line := word.text
			// `--split-string='…'`: the command line is the option's value.
			if strings.HasPrefix(line, "-") {
				if _, value, ok := strings.Cut(line, "="); ok {
					line = value
				}
			}
			if reason := harnessOnlyIn(codeWords(line), depth+1); reason != "" {
				return reason
			}
		}
		if commandRunners[strings.TrimSuffix(base, ".exe")] {
			runner = true
		}
		// What is in command position next. Shell grammar keeps it: an
		// assignment, a reserved word or grouping (`(`, `{`, `!`, `then`,
		// `do`, …), a function head `name()`. A program wrapper (`sudo`,
		// `timeout`, `env`, …) takes options whose arity this rule cannot
		// know — `sudo -u x`, `timeout -s KILL 5`, `env -u HOME` — so after
		// one, every remaining word of the command is a candidate.
		switch {
		case commandPosition && isAssignmentWord(word.text):
		case commandPosition && (shellGrammar[word.text] || strings.HasSuffix(word.text, "()")):
		case commandWrappers[strings.TrimSuffix(base, ".exe")]:
			commandPosition, wrapped = true, true
		case wrapped:
		default:
			commandPosition = false
		}
	}
	return ""
}

// shellGrammar are the reserved words and grouping tokens after which the
// next word is still a command: `( devcouncil …)`, `! devcouncil …`,
// `if …; then devcouncil …`, `coproc devcouncil …`.
var shellGrammar = map[string]bool{
	"(": true, "{": true, "!": true, "if": true, "then": true, "else": true, "elif": true,
	"do": true, "while": true, "until": true, "coproc": true, "function": true,
}

// commandSegments splits a command line at the operators that separate
// commands — `;`, `&`, `|` and newlines — outside quotes.
//
// The `&` of a descriptor redirection (`2>&1`, `>&2`, `<&3`, `>&-`) and the
// `|` of `>|` belong to a redirection operator, not to a separator: sh and
// bash both read `cmd 2>&1 arg` as one command whose arguments include arg.
// `&>` is not merged here, because sh reads `cmd &>f` as `cmd &` followed by
// `>f`; bashCommandSegments gives bash's reading.
func commandSegments(text string) []string {
	return splitCommandSegments(text, shSegments)
}

// bashCommandSegments is commandSegments as bash reads the line: `&>f` and
// `&>>f` are also redirections of the command they follow.
func bashCommandSegments(text string) []string {
	return splitCommandSegments(text, bashSegments)
}

// operatorSegments cuts the line at every unquoted `;`, `&`, `|` and newline,
// including the `&` and `|` of a redirection operator. It splits more than
// either shell does, so a scan that must hold under every reading of the
// line can add it as one more.
func operatorSegments(text string) []string {
	return splitCommandSegments(text, everyOperatorSegments)
}

type segmentMode int

const (
	shSegments segmentMode = iota
	bashSegments
	everyOperatorSegments
)

func splitCommandSegments(text string, mode segmentMode) []string {
	bashAmpRedirect := mode == bashSegments
	var out []string
	var cur strings.Builder
	quote := rune(0)
	// prev is the previous rune when it was read unquoted and unescaped, so
	// only a live `>` or `<` makes the `&` or `|` after it a redirection.
	prev := rune(0)
	runes := []rune(text)
	for i := 0; i < len(runes); {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			cur.WriteString(string(runes[i:next]))
			quote = nq
			prev = 0
			i = next
			continue
		}
		r := runes[i]
		if quote != 0 {
			cur.WriteRune(r)
			prev = 0
			i++
			continue
		}
		redirect := mode != everyOperatorSegments &&
			((r == '&' && (prev == '>' || prev == '<')) ||
				(r == '|' && prev == '>') ||
				(bashAmpRedirect && r == '&' && i+1 < len(runes) && runes[i+1] == '>'))
		if !redirect && (r == ';' || r == '&' || r == '|' || r == '\n') {
			out = append(out, cur.String())
			cur.Reset()
			prev = 0
			if bashAmpRedirect && r == '&' && i+1 < len(runes) && runes[i+1] == '&' {
				// `&&` is one operator: its second `&` must not be read as
				// the start of `&>`.
				i++
			}
			i++
			continue
		}
		cur.WriteRune(r)
		prev = r
		if redirect {
			// `>&` is complete; a `>` or `<` right after it starts no
			// further operator with the next `&`.
			prev = 0
		}
		i++
	}
	return append(out, cur.String())
}

func hostReviewWrite(args []shellWord) string {
	args, reason := withoutHostProgressOption(args)
	if reason != "" {
		return reason
	}
	if len(args) == 0 {
		return ""
	}
	sub := args[0]
	if sub.expands {
		return "the host subcommand `" + sub.text + "` is expanded by the shell, so which host command " +
			"runs — possibly `devcouncil review record`, which only the harness may run — cannot be " +
			"read from the line. Spell the subcommand out."
	}
	if sub.text != "review" || len(args) < 2 {
		return ""
	}
	action := args[1]
	if reviewReadSubcommands[action.text] && !action.expands {
		return ""
	}
	return "`devcouncil review " + action.text + "` is refused: only `review subject` and `review list` may run " +
		"in an agent's shell. `devcouncil review record` writes the independent review an llm_review " +
		"acceptance criterion is discharged by; it is run by the harness that ran the reviewers, or by " +
		"a person, never by the agent whose work was reviewed — an agent that could record its own " +
		"review could discharge the criterion by asserting it. Finish the change and ask for the review."
}

// withoutHostProgressOption drops the host's --progress option and its value
// from the words before the subcommand. The host removes it before it
// dispatches (presentationArgs in cmd/devcouncil), so
// `devcouncil --progress never review record` runs `review record`. The option
// and its value are stepped over only when both are fully literal (no
// expansion of any kind, quoted or not, the same notion the subcommand word
// is read with): a computed value may itself be, or split into, the
// subcommand, and a quoted one (`--progress="$p"`, `"--progress=$p"`) was
// refused as an expanding first host word before this option was read, so it
// is refused here too.
// After the subcommand the words are left as they are, so hostReviewWrite
// keeps refusing a `review` action it cannot read (`review --progress …`).
func withoutHostProgressOption(args []shellWord) ([]shellWord, string) {
	computed := func(w shellWord) string {
		return "the host option `--progress` takes the value `" + w.text + "`, which the shell expands and may " +
			"split into the subcommand — possibly `devcouncil review record`, which only the harness may run — " +
			"so which host command runs cannot be read from the line. Spell the value out."
	}
	for i := 0; i < len(args); i++ {
		w := args[i]
		switch {
		case w.text == "--progress" && !w.expands:
			if i+1 < len(args) {
				if args[i+1].expands {
					return nil, computed(args[i+1])
				}
				i++
			}
		case strings.HasPrefix(w.text, "--progress="):
			if w.expands {
				return nil, computed(w)
			}
		default:
			return args[i:], ""
		}
	}
	return nil, ""
}

func storeReviewWrite(args []shellWord) string {
	for _, arg := range args {
		switch {
		case strings.EqualFold(arg.text, "review-append"):
			return "`dcstore review-append` writes the independent review an llm_review acceptance " +
				"criterion is discharged by, which only the harness that ran the reviewers may record."
		case strings.EqualFold(arg.text, "serve"):
			return "`dcstore serve` takes its requests on stdin, where no word of this line shows " +
				"whether one records a review — which only the harness that ran the reviewers may do."
		case arg.expands:
			return "a dcstore argument (`" + arg.text + "`) is expanded by the shell, so whether it writes a " +
				"review — which only the harness may record — cannot be read from the line."
		}
	}
	return ""
}

// binaryOf names which guarded binary a word runs, if any. A backslash left
// in the word is read as a Windows path separator (`C:\bin\devcouncil.exe`);
// shellWords has already consumed the ones that escaped a character.
func binaryOf(word string) string {
	word = strings.TrimLeft(word, "({")
	base := strings.ToLower(path.Base(strings.ReplaceAll(word, `\`, "/")))
	for _, suffix := range []string{".exe", ".cmd", ".bat"} {
		if strings.HasSuffix(base, suffix) {
			base = strings.TrimSuffix(base, suffix)
			break
		}
	}
	switch base {
	case "dev", "devc", "devcouncil":
		return "host"
	case "dcstore", "devc-store", "dc-store":
		return "store"
	}
	return ""
}

// codeFlag reports whether a word is the flag that hands the next argument to
// a shell or interpreter as code: a short-option cluster holding c or e in
// either case (`-c`, `-lc`, `-ec`, `-e`, `-E`, `-Command`), or --command /
// --eval / --exec.
func codeFlag(word string) bool {
	switch strings.ToLower(word) {
	case "--command", "--eval", "--exec", "-command", "-encodedcommand", "--split-string":
		return true
	}
	if strings.HasPrefix(strings.ToLower(word), "--split-string=") {
		return true
	}
	if len(word) < 2 || word[0] != '-' || word[1] == '-' {
		return false
	}
	for _, c := range word[1:] {
		if !(c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z') {
			return false
		}
	}
	return strings.ContainsAny(strings.ToLower(word[1:]), "ce")
}

// codeWords reads a command line that may be code in another language: valid
// escape sequences (\xHH, \uHHHH, \UHHHHHHHH, \t, \n, \r) are decoded, the
// punctuation that separates a call from its arguments (`(`, `)`, `,`, `[`,
// `]`, `{`, `}`, quotes) separates words here, and `$` is separated from any
// preceding token so `devcouncil${IFS}review${IFS}record`,
// `{devcouncil,review,record}`, and `os.system('\x64evc review record')` can
// all be inspected by shellWords and binaryOf. `;` stays, to separate commands.
func codeWords(text string) string {
	var b strings.Builder
	b.Grow(len(text))
	for i := 0; i < len(text); {
		var r rune
		var advance int
		if text[i] == '\\' && i+1 < len(text) {
			switch text[i+1] {
			case 't':
				r, advance = '\t', 2
			case 'n':
				r, advance = '\n', 2
			case 'r':
				r, advance = '\r', 2
			case 'x':
				if val, ok := decodeHexEscape(text[i+2:], 2); ok {
					r, advance = val, 4
				}
			case 'u':
				if val, ok := decodeHexEscape(text[i+2:], 4); ok {
					r, advance = val, 6
				}
			case 'U':
				if val, ok := decodeHexEscape(text[i+2:], 8); ok {
					r, advance = val, 10
				}
			}
		}
		if advance == 0 {
			r, advance = utf8.DecodeRuneInString(text[i:])
		}
		i += advance
		switch r {
		case '(', ')', ',', '[', ']', '{', '}', '\'', '"', '`':
			b.WriteByte(' ')
		case '$':
			b.WriteString(" $")
		default:
			b.WriteRune(r)
		}
	}
	return b.String()
}

func decodeHexEscape(s string, digits int) (rune, bool) {
	if len(s) < digits {
		return 0, false
	}
	var val uint32
	for i := 0; i < digits; i++ {
		c := s[i]
		var d uint32
		switch {
		case c >= '0' && c <= '9':
			d = uint32(c - '0')
		case c >= 'a' && c <= 'f':
			d = uint32(c-'a') + 10
		case c >= 'A' && c <= 'F':
			d = uint32(c-'A') + 10
		default:
			return 0, false
		}
		val = (val << 4) | d
	}
	if val > utf8.MaxRune || !utf8.ValidRune(rune(val)) {
		return 0, false
	}
	return rune(val), true
}
