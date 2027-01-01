package policy

import (
	"strings"
	"unicode"
)

// runsForFiles reports whether runes, which follow a bracket at the end of a
// word, are the qualifiers of a file pattern with a command among them: zsh
// runs what `e:…:` holds, or the one word behind `+`, for every file.
//
// The same brackets are an everyday choice of names in bash
// (`!(node_modules|dist)`), so a letter and a sign alone say little. zsh wants
// the sign behind `e` a second time, and no `|` outside quotes.
func runsForFiles(runes []rune) bool {
	text, special, ok := patternQualifiers(runes)
	if !ok {
		return false
	}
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
		if at := strings.IndexRune("[{<", sign); at >= 0 {
			closing = rune("]}>"[at])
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
// ok is false when runes cannot be qualifiers.
func patternQualifiers(runes []rune) (text []rune, special int, ok bool) {
	quote, choice := rune(0), false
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
			return append(text, '`'), special, true
		case r == '$':
			special, text = len(text), append(text, '$')
			end, ends := afterVariable(runes, i)
			if !ends {
				return append(text, '`'), special, true
			}
			i = end
		case quote == 0 && r == ')':
			if choice && !strings.HasPrefix(string(text), "#q") {
				return nil, 0, false
			}
			return text, special, len(text) > 0
		case quote == 0 && (r == '(' || unicode.IsSpace(r)):
			return nil, 0, false
		default:
			choice = choice || quote == 0 && r == '|'
			if strings.ContainsRune(" \t\n;&|<>", r) {
				special = len(text)
			}
			text = append(text, r)
		}
	}
	return nil, 0, false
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
