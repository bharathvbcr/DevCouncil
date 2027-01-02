package policy

import (
	"slices"
	"strings"
	"unicode"
)

// runsForFiles reports whether runes, which follow a bracket behind before, are
// the qualifiers of a file pattern with a command among them: zsh runs what
// `e:…:` holds, or the one word behind `+`, for every file.
//
// Two readings answer. By its looks (looksRun) a command is known from the signs
// around it, wherever the bracket stands. atEnd is what qualifiersRun says, which
// reads the list as zsh does, letter by letter, and counts only for a bracket that
// ends its word (endsWord).
func runsForFiles(before rune, runes []rune) (looks, atEnd bool) {
	text, special, spaced, ok, tooDeep := patternQualifiers(runes)
	if tooDeep {
		return true, true
	}
	if !ok {
		return false, false
	}
	looks = !spaced && looksRun(text, special)
	// In bash these begin a choice of names, and `!(tests)` or `!(.eslintrc.js)`
	// is an everyday one, though zsh finds a command in both. It runs that only
	// for a file whose own name ends in the sign.
	if strings.ContainsRune("!@+", before) && onlyNames(text) {
		return looks, false
	}
	return looks, qualifiersRun(text)
}

// onlyNames is whether text holds nothing that names and patterns seldom hold.
func onlyNames(text []rune) bool {
	if text[len(text)-1] == '`' { // what a substitution leaves
		text = text[:len(text)-1]
	}
	return !slices.ContainsFunc(text, func(r rune) bool { return !isNameRune(r) && !strings.ContainsRune("._-/*?[]{}=,@~%+^$", r) })
}

// endsWord reports whether the word of a pattern can end at i, behind the
// bracket of its qualifiers. A quote, a variable or braces may come to nothing.
// Behind `(#q…)` more qualifiers can follow.
func endsWord(runes []rune, i int, explicit bool) bool {
	return i >= len(runes) || explicit && runes[i] == '(' || !isNameRune(runes[i]) && !strings.ContainsRune("._-/*?[(~^#%+=:@!", runes[i])
}

// qualifiersRun reads text as zsh reads the qualifiers of a pattern (zglob in its
// Src/glob.c, 5.9) and reports whether one of them runs a command. Zsh reads the
// whole list before it runs any, so a list with a mistake in it runs none.
//
// What a substitution leaves is not known. Where a qualifier could begin it may
// be one that runs a command, and where a number or a name belongs it is taken
// for that. A variable in the place of a qualifier is not refused.
func qualifiersRun(text []rune) bool {
	if explicitQualifiers(text) {
		text = text[2:]
	}
	cut := len(text) > 0 && text[len(text)-1] == '`'
	if cut {
		text = text[:len(text)-1]
	}
	runs, negated := false, false
	for i := 0; i < len(text); {
		r := text[i]
		i++
		read := true
		switch r {
		case ':', '$': // modifiers follow, and run nothing
			return runs
		case '^':
			negated = !negated
		case ',':
			negated = false
		case '-', '@', '=', 'p', '/', '.', '*', 'R', 'W', 'X', 'A', 'I', 'E', 'r', 'w', 'x', 's', 'S', 't', 'U', 'G', 'F', 'M', 'T', 'N', 'D', 'n':
		case '%':
			if i < len(text) && (text[i] == 'b' || text[i] == 'c') {
				i++
			}
		case 'd', 'l':
			i, read = afterNumber(text, i, "")
		case 'Y':
			if !negated {
				i, read = afterNumber(text, i, "")
			}
		case 'L':
			i, read = afterNumber(text, i, "pPkKmMgGtT")
		case 'a', 'm', 'c':
			i, read = afterNumber(text, i, "hmwMsd")
		case 'u', 'g':
			if i < len(text) && (text[i] == '$' || unicode.IsDigit(text[i])) {
				i, read = afterNumber(text, i, "")
			} else {
				i, _, read = afterArgument(text, i)
			}
		case 'f':
			if i < len(text) && strings.ContainsRune("=+-?$01234567", text[i]) {
				for i++; i < len(text) && strings.ContainsRune("?$01234567", text[i]); i++ {
				}
			} else {
				i, _, read = afterArgument(text, i)
			}
		case 'P':
			i, _, read = afterArgument(text, i)
		case '[':
			end := slices.Index(text[i:], ']')
			if end < 0 {
				read = false
				break
			}
			// Zsh calculates what is in here, and looks into its quotes for it.
			if index := string(text[i : i+end]); strings.Contains(index, "$(") || strings.Contains(index, "`") {
				return true
			}
			i += end + 1
		case 'o', 'O', 'e', '+':
			if r == 'o' || r == 'O' {
				if i == len(text) {
					return cut
				}
				r = text[i]
				i++
			}
			switch {
			case r == 'e':
				if i == len(text) {
					return cut
				}
				end, empty, closed := afterArgument(text, i)
				if !closed || text[i] == '$' {
					// A value that is not known can hold the other sign.
					return cut || slices.Contains(text[i:], '$')
				}
				runs, i = runs || !empty, end
			case r == '+':
				if i == len(text) {
					return cut
				}
				if text[i] == '$' {
					return true
				}
				from := i
				for i < len(text) && isNameRune(text[i]) {
					i++
				}
				if i == from {
					return false
				}
				runs = true
			case !strings.ContainsRune("nLlamcdN", r):
				return false
			}
		default:
			return false
		}
		if !read {
			return cut && runs
		}
	}
	return runs || cut
}

// explicitQualifiers is whether text is behind `(` in `(#q…)`.
func explicitQualifiers(text []rune) bool {
	return len(text) > 1 && text[0] == '#' && text[1] == 'q'
}

// afterNumber returns the end of a number at i, which one of units and a sign may
// begin. A variable counts as a digit.
func afterNumber(text []rune, i int, units string) (end int, ok bool) {
	if i < len(text) && strings.ContainsRune(units, text[i]) {
		i++
	}
	if i < len(text) && (text[i] == '+' || text[i] == '-') {
		i++
	}
	for end = i; end < len(text) && (text[end] == '$' || text[end] >= '0' && text[end] <= '9'); end++ {
	}
	return end, end > i
}

// afterArgument returns the end of an argument that stands between the sign at i
// and the same sign, or the bracket that closes it. Any character is such a sign.
// Paired brackets track nesting depth so nested delimiters inside the argument do
// not terminate it early.
func afterArgument(text []rune, i int) (end int, empty, ok bool) {
	if i >= len(text) {
		return i, false, false
	}
	open := text[i]
	if at := strings.IndexRune("([{<", open); at >= 0 {
		closing := rune(")]}>"[at])
		depth := 1
		for j := i + 1; j < len(text); j++ {
			switch text[j] {
			case open:
				depth++
			case closing:
				depth--
				if depth == 0 {
					return j + 1, j == i+1, true
				}
			}
		}
		return i, false, false
	}
	length := slices.Index(text[i+1:], open)
	return i + length + 2, length == 0, length >= 0
}

// looksRun is whether text holds a command by its signs. The same brackets are an
// everyday choice of names in bash (`!(node_modules|dist)`), so a letter and a
// sign alone say little. zsh wants the sign behind `e` a second time.
func looksRun(text []rune, special int) bool {
	// Where each sign stands last, and where it last ends a qualifier.
	last, lastEnd := map[rune]int{}, map[rune]int{}
	for i, r := range text {
		last[r] = i
		if i+1 == len(text) || text[i+1] == ':' || text[i+1] == ',' {
			lastEnd[r] = i
		}
	}
	for i := 0; i+1 < len(text); i++ {
		sign := text[i+1]
		if text[i] == '+' {
			if unicode.IsDigit(sign) && i > 0 && strings.ContainsRune(numberedQualifiers, text[i-1]) || isMode(text, i) {
				continue
			}
			if isNameRune(sign) || sign == '$' || sign == '`' {
				return true
			}
		}
		if text[i] != 'e' || isNameRune(sign) && sign != '_' || sign == '$' {
			continue
		}
		closing := sign
		if at := strings.IndexRune("([{<", sign); at >= 0 {
			closing = rune(")]}>"[at])
		}
		substituted := text[len(text)-1] == '`'
		switch {
		case substituted: // what it leaves is not known
			return true
		case last[closing] < i+3: // it does not end, or is empty
		case !strings.ContainsRune(signsInNames, sign), special > i+1, lastEnd[closing] >= i+3 && !isDigitRange(sign, text[i+2]):
			return true
		}
	}
	return false
}

const (
	// numberedQualifiers are the letters a number can follow, as in `Lk+10`.
	numberedQualifiers = "LlacmMwhsdkKpPbBgGtT"
	// signsInNames are those that names of files and patterns hold beside
	// letters and digits. One behind an `e` says nothing until it comes again
	// at the end, or something stands behind it that names seldom hold.
	signsInNames = " ._-/*?[{}=,@~%+^"
	// maxQualifierDepth caps nested unquoted parentheses inside `(#q…)` so
	// repeated `*(#q` sequences stop scanning quickly and fail closed.
	maxQualifierDepth = 32
)

func isNameRune(r rune) bool {
	return r == '_' || unicode.IsLetter(r) || unicode.IsDigit(r)
}

// isMode is whether the sign at i belongs to the file mode of an `f` qualifier,
// as in `f:u+x:`.
func isMode(text []rune, i int) bool {
	const longest = 32 // characters of a mode that are looked at
	for at := i - 1; at > 0 && at > i-longest; at-- {
		if !strings.ContainsRune("ugoarwxst=+-,", text[at]) {
			return text[at-1] == 'f' && !isNameRune(text[at])
		}
	}
	return false
}

// isDigitRange is whether sign and next begin a set of digits, as in `[0-9]`.
func isDigitRange(sign, next rune) bool {
	return sign == '[' && unicode.IsDigit(next)
}

// patternQualifiers returns runes up to the bracket that closes them, without
// quotes. A variable is a `$`, and a substitution, or a variable that is not read
// to its end, ends the text with a backtick.
// special is where the last sign stands that names seldom hold: a quote that
// opens, a space, a variable, or what the shell would read.
//
// spaced is whether a space stands in them outside quotes. To zsh it is one more
// character there. Of a list written with one the signs say nothing.
//
// ok is false when runes cannot be qualifiers: with a `|` or a bracket outside
// quotes they are a pattern, unless `#q` says otherwise. Nested brackets behind
// `#q` are tracked up to maxQualifierDepth; deeper nesting returns tooDeep so
// callers fail closed without quadratic rescanning.
func patternQualifiers(runes []rune) (text []rune, special int, spaced, ok, tooDeep bool) {
	quote, choice, innerDepth := rune(0), false, 0
	for i := 0; i < len(runes); {
		next, now, handled := shellQuoteStep(runes, i, quote)
		if handled {
			switch {
			case now != quote && now != 0:
				special = len(text)
			case next == i+2 && quote != ansiCQuote && now == quote && runes[i+1] == '\n': // the line goes on
			case now == quote && (quote != 0 || next == i+2):
				if r := runes[next-1]; strings.ContainsRune(" \t\n;&|<>$`", r) {
					special = len(text)
				}
				text = append(text, runes[next-1])
			}
			quote, i = now, next
			continue
		}
		r := runes[i]
		i++
		switch {
		case r == '`' || r == '$' && i < len(runes) && runes[i] == '(':
			return append(text, '`'), special, spaced, true, false
		case r == '$':
			special, text = len(text), append(text, '$')
			end, ends := afterVariable(runes, i)
			if !ends {
				return append(text, '`'), special, spaced, true, false
			}
			i = end
		case quote == 0 && r == ')' && innerDepth > 0:
			innerDepth--
			text = append(text, r)
		case quote == 0 && r == '(' && explicitQualifiers(text):
			if innerDepth >= maxQualifierDepth {
				return nil, 0, false, false, true
			}
			innerDepth++
			text = append(text, r)
		case quote == 0 && r == ')':
			if choice && !explicitQualifiers(text) {
				return nil, 0, false, false, false
			}
			return text, special, spaced, len(text) > 0, false
		case quote == 0 && r == '(':
			return nil, 0, false, false, false
		default:
			choice = choice || quote == 0 && r == '|'
			spaced = spaced || quote == 0 && unicode.IsSpace(r)
			if strings.ContainsRune(" \t\n;&|<>", r) {
				special = len(text)
			}
			text = append(text, r)
		}
	}
	return nil, 0, false, false, false
}

// afterVariable returns the end of the variable whose `$` stands before i. ends
// is false for one with more in its brackets than is looked at.
func afterVariable(runes []rune, i int) (end int, ends bool) {
	const longest = 1000
	if i < len(runes) && runes[i] == '{' {
		for end = i; end < len(runes) && end < i+longest; end++ {
			if runes[end] == '}' {
				return end + 1, true
			}
		}
		return end, false
	}
	for end = i; end < len(runes) && isNameRune(runes[end]); end++ {
	}
	return end, true
}
