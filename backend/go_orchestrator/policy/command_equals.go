package policy

import (
	"slices"
	"strings"
	"unicode"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// lineReadings returns the lines a gate judges in place of command: every
// reading of its variables (expandBindings), those of the line as a shell reads
// its comments (commentReadings), and each of them again as zsh reads a word
// that begins with `=`, which there is the program it names. The most important
// refusal among them is the answer and the files they write are their union, so
// a reading can add a refusal and never take one away.
//
// Both shells are read because the line does not say which one runs it. The
// line's own readings come first, those that name the program in front: of two
// refusals of one weight the first is reported, so a comment changes the reported
// one only for a weightier one. With truncated set, some readings of
// the line are missing and the line as written is among those returned.
//
// The readings in asPrograms (unpeeled) are judged as well, after the others.
func lineReadings(command string, limit *LineTime) (readings, asPrograms []string, truncated bool) {
	readings, truncated = expandBindings(command)
	if truncated {
		readings = append([]string{command}, readings...)
	}
	readings = withNamedFirst(readings)
	others, complete := commentReadings(command)
	for _, other := range others {
		bound, dropped := expandBindings(other)
		truncated = truncated || dropped
		for _, reading := range withNamedFirst(bound) {
			if !slices.Contains(readings, reading) {
				readings = append(readings, reading)
			}
		}
	}
	return readings, unpeeled(readings, limit), truncated || !complete
}

// withNamedFirst is readings behind those of them that name a program with `=`,
// written without it (withProgramsNamed).
func withNamedFirst(readings []string) []string {
	var named []string
	for _, reading := range readings {
		if other := withProgramsNamed(reading); !slices.Contains(readings, other) && !slices.Contains(named, other) {
			named = append(named, other)
		}
	}
	return append(named, readings...)
}

// unpeeledMark is put at the end of a word that a reading takes as the program itself and not
// as something that runs the word behind it: with it, the word is the name of a
// program nobody knows. A private-use character, so that no name anyone writes
// holds it; it never leaves this package.
const unpeeledMark = "\uE000"

// unpeeled returns those of readings that hold a prefix of zsh (zshPrefix) or a
// wrapper with a quoted name, with each of them marked as the program itself.
//
// Bash has no `noglob`, and what the word behind it means there is unknown. An
// unknown program is refused operands that a known one may have, so a line is
// judged this way too, and seeing through the word can only add to a refusal.
// Only a hard refusal of such a reading counts: what is allowed was always
// decided on the line as it is written.
func unpeeled(readings []string, limit *LineTime) []string {
	var marked []string
	for _, reading := range readings {
		if other := markUnpeeled(reading, limit); other != reading {
			marked = append(marked, other)
		}
	}
	return marked
}

func markUnpeeled(line string, limit *LineTime) string {
	var b strings.Builder
	begins, done := true, 0
	for i, r := range line {
		if begins {
			if limit.Up(slowCommands) {
				break
			}
			size := unpeeledWord(line[i:])
			switch {
			case size == 0:
			case withoutQuotes.Replace(line[i:i+size]) != "-":
				b.WriteString(line[done:i+size] + unpeeledMark)
				done = i + size
			case !afterItsWrapper(line[:i]):
				// In front, or the word would be read as an option.
				b.WriteString(line[done:i] + unpeeledMark)
				done = i
			}
		}
		begins = unicode.IsSpace(r) || strings.ContainsRune(wordBreaks, r) || r == '\'' || r == '"'
	}
	return b.String() + line[done:]
}

// wordBreaks are the characters, beside white space, a word ends at.
const wordBreaks = ";&|(){}<>`"

var withoutQuotes = strings.NewReplacer(`\`, "", "'", "", `"`, "")

// unpeeledWord returns the length of the word text begins with when that is a
// prefix of zsh, quoted or not, or a wrapper whose name begins inside quotes,
// and 0 otherwise.
func unpeeledWord(text string) int {
	if end := strings.IndexFunc(text, func(r rune) bool {
		return unicode.IsSpace(r) || strings.ContainsRune(wordBreaks, r)
	}); end >= 0 {
		text = text[:end]
	}
	if text == "" {
		return 0
	}
	name := withoutQuotes.Replace(text)
	switch head := text[:1]; head {
	case "'", `"`:
		// An odd quote opens a longer text, whose first word this is not.
		if strings.Count(text, head)%2 != 0 {
			return 0
		}
	case `\`:
	default:
		if name == "nocorrect" || name == "repeat" {
			return len(text)
		}
		if name != "noglob" && name != "-" {
			return 0
		}
	}
	if name == "noglob" || name == "-" || commandWrappers[wrapperName(name)] {
		return len(text)
	}
	return 0
}

// afterItsWrapper reports whether text ends in a wrapper that takes a `-` as an
// option, and in options of it: `env - ls` runs ls without the environment.
func afterItsWrapper(text string) bool {
	if at := strings.LastIndexAny(text, wordBreaks+"\n"); at >= 0 {
		text = text[at+1:]
	}
	words := strings.Fields(text)
	for i := len(words) - 1; i >= 0; i-- {
		if wrapperSpecs[wrapperName(withoutQuotes.Replace(words[i]))].assigns {
			return true
		}
		if !strings.HasPrefix(words[i], "-") && !isAssignmentWord(words[i]) {
			return false
		}
	}
	return false
}

// evaluateUnpeeled judges a reading of unpeeled: a hard refusal, or nothing.
func (g CommandGate) evaluateUnpeeled(reading string, task *dc.Task) (Decision, bool) {
	d := g.evaluate(reading, task, 0)
	d.Reason = strings.ReplaceAll(d.Reason, unpeeledMark, "")
	d.Target = strings.ReplaceAll(d.Target, unpeeledMark, "")
	return d, d.Action == Deny && d.Severity == Hard
}

// zshPrefix returns how many words the prefix at words[i] takes, or 0 when none
// is there: zsh runs the command after `noglob`, `nocorrect` and `-`, and after
// `repeat` and its count. They have no options, so the word behind them is the
// command, and what it may do is judged as if it stood alone.
func zshPrefix(words []shellWord, i int) int {
	switch text := words[i].text; {
	case text == "noglob" || text == "-":
		return 1
	case words[i].quotedHead:
		// The other two are reserved words, which a quoted word is not.
	case text == "nocorrect":
		return 1
	case text == "repeat":
		// The count may be written `$(( 1 + 1 ))`, which is several words here.
		n, open := 2, 0
		for j := i + 1; j < len(words); j++ {
			if open += strings.Count(words[j].text, "(") - strings.Count(words[j].text, ")"); open <= 0 {
				break
			}
			n++
		}
		return n
	}
	return 0
}

// withProgramsNamed is line without the `=` each of its words begins with:
// `=git` is git and `=/usr/bin/git` is /usr/bin/git.
//
// It reads text and not words, so a word inside a substitution, behind a
// wrapper or in a string handed to a shell is found where it stands. A word
// also begins after an expansion or a quoted part, either of which may be
// empty. Quoted text that begins with `=` is read the same way; zsh takes it as
// it is, and one more reading of it costs nothing.
func withProgramsNamed(line string) string {
	if !strings.Contains(line, "=") {
		return line
	}
	var b strings.Builder
	runes := []rune(line)
	begins, expands := true, false
	for i, r := range runes {
		if r == '=' && (begins || expands) && i+1 < len(runes) && namesProgram(runes[i+1]) {
			continue
		}
		b.WriteRune(r)
		switch {
		case r == '$':
			begins, expands = false, true
		case unicode.IsSpace(r) || strings.ContainsRune(";&|(){},'\"`", r):
			begins, expands = true, false
		default:
			begins, expands = false, expands && r != '/' && r != '.'
		}
	}
	return b.String()
}

// namesProgram reports whether r, after a `=`, may begin the name of a program.
// Not before an operator, where the `=` stands alone, nor in `==`, `=~` and `=(`.
func namesProgram(r rune) bool {
	return !unicode.IsSpace(r) && !strings.ContainsRune("=~(){},;&|<>", r)
}
