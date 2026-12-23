package policy

import (
	"slices"
	"strings"
	"unicode"
)

// lineReadings returns the lines a gate judges in place of command: every
// reading of its variables (expandBindings), and each of those again as zsh
// reads a word that begins with `=`, which there is the program it names. The
// most important refusal among them is the answer and the files they write are
// their union, so a reading can add a refusal and never take one away.
//
// Both shells are read because the line does not say which one runs it. The
// readings that name the program come first: of two refusals of one weight the
// one that says what is run is reported. With truncated set, some readings of
// the variables are missing and the line as written is among those returned.
func lineReadings(command string) (readings []string, truncated bool) {
	readings, truncated = expandBindings(command)
	if truncated {
		readings = append([]string{command}, readings...)
	}
	var named []string
	for _, reading := range readings {
		if other := withProgramsNamed(reading); !slices.Contains(readings, other) && !slices.Contains(named, other) {
			named = append(named, other)
		}
	}
	return append(named, readings...), truncated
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
