package policy

import (
	"strings"
	"unicode"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// evaluate judges a line as it is written and, when some of its commands stand
// in a subshell, those again on their own. In `(cat "a b")` the brackets are the
// shell's and no part of the words beside them, and every rule is about words.
//
// Of the second reading only a hard refusal counts, so it can add to what the
// line gets and never take away: what is allowed is decided on the line as it is
// written.
func (g CommandGate) evaluate(command string, task *dc.Task, depth int) Decision {
	d := g.evaluateClauses(command, task, depth)
	if refusesForWhatItDoes(d) {
		return d
	}
	grouped, patternRuns := groupedCommands(command)
	if patternRuns {
		taskID := ""
		if task != nil {
			taskID = task.ID
		}
		d, _ = mostImportant([]Decision{d, g.noteHardRules(deny(RuleCommandSubstitution,
			"A file pattern with a command in it is not allowed; run the command on its own, "+
				"and quote the word if its brackets are text.", collapseSpaces(command), taskID))})
	}
	if grouped == "" {
		return d
	}
	inner := g.evaluateClauses(grouped, task, depth)
	if inner.Action != Deny || inner.Severity != Hard {
		return d
	}
	first, _ := mostImportant([]Decision{d, inner})
	return first
}

// openBracket is a round bracket, or a backtick, that is not closed yet.
type openBracket struct {
	at   int
	kind bracketKind
	// quote, words and wordAt are what a substitution interrupts, which goes on
	// behind it.
	quote  rune
	words  clauseWords
	wordAt int
}

type bracketKind int

const (
	// subshell is the bracket of a subshell that no substitution holds.
	subshell bracketKind = iota
	substitution
	otherBracket
)

// groupedCommands returns the commands line runs in subshells, with a new line
// in place of each of their brackets, or "" when there are none. What a
// substitution holds is left as it is: it is judged as a line of its own.
//
// Every bracket that begins a word counts, unless the command in front of it has
// begun with a word the shell does not reserve (`echo (ls)`), or it stands in an
// array or in `[[ … ]]`. A bracket too many costs a refusal at most.
//
// One that closes nothing ends a pattern of `case`, which may have closed a
// subshell too early here, and the whole line counts as grouped then. Behind
// brackets a command follows: they are those of a function's head, a pattern or
// a list.
//
// One that is never closed, as in `${a:-(}`, is text. The line is read again
// without it, and all of it counts as grouped.
//
// patternRuns is whether the brackets at the end of a file pattern name a
// command (runsForFiles).
func groupedCommands(line string) (grouped string, patternRuns bool) {
	if !strings.Contains(line, ")") {
		return "", false
	}
	runes := []rune(line)
	tests := true
	found := findBrackets(runes, tests, nil)
	if !found.whole {
		tests = false
		found = findBrackets(runes, tests, nil)
	}
	all, patternRuns := len(found.unclosed) > 0, found.patternRuns
	if all {
		found = findBrackets(runes, tests, found.unclosed)
	}
	return cutGroups(runes, found.groups, found.patterns, all || len(found.patterns) > 0), patternRuns || found.patternRuns
}

// lineBrackets is what the round brackets of a line are.
type lineBrackets struct {
	// groups is where the subshells begin and end, patterns the brackets that
	// close nothing, unclosed those that nothing closes and that are no subshell.
	groups             map[int]int
	patterns, unclosed map[int]bool
	// patternRuns is groupedCommands's.
	patternRuns bool
	// whole is false when a test does not end.
	whole bool
}

// findBrackets reads the brackets of runes. With tests set, `[[` begins a test.
// The brackets in text are none.
func findBrackets(runes []rune, tests bool, text map[int]bool) lineBrackets {
	found := lineBrackets{groups: map[int]int{}, patterns: map[int]bool{}, unclosed: map[int]bool{}}
	var open []openBracket
	quote, wordAt := rune(0), 0
	words := clauseWords{tests: tests}
	for i := 0; i < len(runes); i++ {
		if next, now, handled := shellQuoteStep(runes, i, quote); handled {
			quote, i = now, next-1
			continue
		}
		var top openBracket
		if len(open) > 0 {
			top = open[len(open)-1]
		}
		switch r := runes[i]; {
		case text[i]:
		case r == '`' && len(open) > 0 && runes[top.at] == '`':
			open, quote, words, wordAt = open[:len(open)-1], top.quote, top.words, top.wordAt
		case r == '`':
			open = append(open, openBracket{i, substitution, quote, words, wordAt})
			quote, words, wordAt = 0, clauseWords{tests: tests}, i+1
		case r == '$' && i+1 < len(runes) && runes[i+1] == '(' && !text[i+1]:
			i++
			open = append(open, openBracket{i, substitution, quote, words, wordAt})
			quote, words, wordAt = 0, clauseWords{tests: tests}, i+1
		case quote != 0:
		case r == '#' && i == wordAt && !words.inTest:
			for i+1 < len(runes) && runes[i+1] != '\n' {
				i++
			}
		case r == '(':
			begins := words.bracket(runes[wordAt:i])
			// A test reads only qualifiers that say so.
			glued := i > wordAt && (!begins || words.inTest)
			if endsPattern(runes, wordAt, i, glued) && (!words.inTest || strings.HasPrefix(string(runes[i+1:min(i+3, len(runes))]), "#q")) {
				found.patternRuns = found.patternRuns || runsForFiles(runes[i-1], runes[i+1:])
			}
			if begins && top.kind == subshell && !words.inTest {
				open, found.groups[i] = append(open, openBracket{at: i}), len(runes)
			} else {
				open = append(open, openBracket{at: i, kind: otherBracket})
			}
			if begins {
				wordAt = i + 1
			}
		case r == ')' && len(open) == 0:
			found.patterns[i], wordAt = true, i+1
			words.next()
		case r == ')' && runes[top.at] == '(':
			open = open[:len(open)-1]
			if top.kind == substitution {
				quote, words, wordAt = top.quote, top.words, top.wordAt
				continue
			}
			if top.kind == subshell {
				found.groups[top.at] = i
			}
			if top.kind == subshell || words.inTest || i == top.at+1 || unicode.IsSpace(runes[i-1]) {
				wordAt = i + 1
				words.next()
			}
		case strings.ContainsRune(";&|\n\r", r) && !isRedirection(runes, i):
			words.end(runes[wordAt:i])
			wordAt = i + 1
			words.next()
		case unicode.IsSpace(r):
			words.end(runes[wordAt:i])
			wordAt = i + 1
		}
	}
	words.end(runes[min(wordAt, len(runes)):])
	found.whole = !words.inTest
	for _, bracket := range open {
		if bracket.kind != subshell {
			found.unclosed[bracket.at] = true
		}
	}
	return found
}

// endsPattern reports whether the bracket at i can hold the qualifiers of a file
// pattern: behind a part of a word (glued), or behind another bracket. That of
// `a=(`, `<(`, `${(` and `>(` is none, unless the `>` ends a range of numbers (`<->`).
func endsPattern(runes []rune, wordAt, i int, glued bool) bool {
	if i == 0 {
		return false
	}
	switch runes[i-1] {
	case ')':
		return true
	case '=', '<':
		return false
	case '{':
		if i >= 2 && runes[i-2] == '$' && !isEscaped(runes, i-2) {
			return false
		}
	case '>':
		if !glued || i <= wordAt+2 || (runes[i-2] != '-' && !unicode.IsDigit(runes[i-2])) {
			return false
		}
		for j := i - 3; j >= wordAt; j-- {
			if runes[j] == '<' {
				return true
			}
			if runes[j] != '-' && !unicode.IsDigit(runes[j]) {
				return false
			}
		}
		return false
	}
	return glued
}

func isEscaped(runes []rune, i int) bool {
	slashes := 0
	for j := i - 1; j >= 0 && runes[j] == '\\'; j-- {
		slashes++
	}
	return slashes%2 == 1
}

// isRedirection reports whether the `&` or `|` at i belongs to a redirection, as
// in `2>&1` and `>|x`.
func isRedirection(runes []rune, i int) bool {
	return i > 0 && (runes[i] == '&' || runes[i] == '|') && (runes[i-1] == '<' || runes[i-1] == '>')
}

// clauseWords follows the words of a command as far as it matters to a bracket
// that begins one.
type clauseWords struct {
	// tests is whether `[[` is known, inTest whether one is open.
	tests, inTest bool
	// plain is set once a word stands where the command does that the shell does
	// not reserve. An argument or an operand of the shell's own words is none.
	plain bool
	// free is how many of the next words are such operands.
	free int
}

// anyWords is more words than a command has.
const anyWords = 1 << 30

// next begins another command.
func (c *clauseWords) next() {
	if !c.inTest {
		c.plain, c.free = false, 0
	}
}

// end takes word in, which has ended.
func (c *clauseWords) end(word []rune) {
	const longest = 16 // more than any reserved word has
	text := strings.ReplaceAll(string(word[:min(len(word), longest)]), "\\\n", "")
	if strings.HasPrefix(text, "{{") && strings.Trim(text, "{") == "" {
		text = "{" // to zsh each of them begins a list
	}
	switch {
	case text == "":
	case c.inTest:
		if text == "]]" {
			c.inTest = false
			c.next()
		}
	case text == "}": // zsh needs no `;` in front of it
		c.free, c.plain = anyWords, false
	case c.plain:
	case text == "[[" && c.tests:
		c.inTest = true
	case c.free > 0:
		c.free--
	case strings.HasPrefix(text, "-"): // an option of time
	case strings.ContainsAny(text, "<>"):
		if last := word[len(word)-1]; strings.ContainsRune("<>&|!", last) {
			c.free = 1 // where it leads
		}
	default:
		operands, opens := openingWords[text]
		c.free, c.plain = operands, !opens && !shellReservedPrefixes[text]
	}
}

// bracket reports whether one behind before, the part of a word in front of it,
// can begin a subshell.
func (c *clauseWords) bracket(before []rune) bool {
	if n := len(before); n > 0 {
		switch before[n-1] {
		case '<', '>':
			return false // a substitution
		case '=':
			return n == 1 // `=(`, and not an array
		}
	}
	was := *c
	c.end(before)
	if len(before) > 0 && c.plain {
		*c = was
		return false
	}
	return !c.plain
}

// openingWords are the words behind which a command can stand, beside those of
// shellReservedPrefixes, with the number of words that may be in between.
var openingWords = map[string]int{
	"time": 0, "noglob": 0, "nocorrect": 0, "always": 0, "in": 0, "[[": anyWords,
	"coproc": 1, "repeat": 1, "function": anyWords,
	"if": anyWords, "elif": anyWords, "while": anyWords, "until": anyWords,
	"for": anyWords, "foreach": anyWords, "select": anyWords, "case": anyWords,
	"done": anyWords, "fi": anyWords, "esac": anyWords, "end": anyWords,
}

// cutGroups returns what runes hold between the brackets of groups, or all of
// them with all set. `((` that closes with `))` is arithmetic and no group.
func cutGroups(runes []rune, groups map[int]int, patterns map[int]bool, all bool) string {
	var arithmetic []int
	for from, to := range groups {
		if inner, ok := groups[from+1]; ok && inner == to-1 {
			arithmetic = append(arithmetic, from, from+1)
		}
	}
	for _, at := range arithmetic {
		delete(groups, at)
	}
	if len(groups) == 0 {
		return ""
	}
	ends := make(map[int]bool, len(groups))
	for _, to := range groups {
		ends[to] = true
	}
	var b strings.Builder
	depth := 0
	for i, r := range runes {
		_, begins := groups[i]
		switch {
		case begins:
			depth++
			b.WriteByte('\n')
		case ends[i]:
			depth--
			b.WriteByte('\n')
		case patterns[i]:
			b.WriteByte('\n')
		case depth > 0 || all:
			b.WriteRune(r)
		}
	}
	return strings.TrimSpace(b.String())
}
