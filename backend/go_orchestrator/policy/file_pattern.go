package policy

import (
	"strings"
	"unicode"
)

// runsForFiles reports whether runes, which follow `(` after prefix at the end
// of a word, are a zsh glob qualifier candidate that is not on the strict
// side-effect-free allowlist.
//
// Parenthesized word suffixes are first classified into bash/ksh extglob
// filename patterns versus zsh glob qualifier candidates. Any zsh qualifier
// candidate is parsed left-to-right against an explicit allowlist of safe,
// side-effect-free zsh qualifiers and fails closed (returning true) on any
// unrecognized token, `e` qualifier with any delimiter, `+` function
// qualifier, variable expansion, or malformed syntax.
func runsForFiles(prefix rune, runes []rune) bool {
	cand, ok := patternQualifiers(runes)
	if !ok {
		return false
	}
	if cand.hasSub {
		return true
	}
	if isExtglobFilenamePattern(prefix, cand) {
		return false
	}
	return !parseZshQualifiers(cand.text, false)
}

// qualifierCandidate holds the unquoted contents and structural metadata of a
// parenthesized word suffix.
type qualifierCandidate struct {
	text      []rune
	hasQuote  bool // contained any quoting or backslash escape
	hasChoice bool // contained an unquoted '|'
	hasMeta   bool // contained shell metacharacters ($, `, whitespace, ;, &, |, <, >)
	hasSub    bool // contained $(...), `...`, or unterminated ${...}
	terminal  bool // closing ')' is at a word boundary
}

// isExtglobFilenamePattern reports whether a parenthesized suffix after prefix
// can be classified as a bash/ksh extglob filename pattern or glob alternation
// group rather than a zsh glob qualifier candidate.
func isExtglobFilenamePattern(prefix rune, cand qualifierCandidate) bool {
	hasHashQ := len(cand.text) >= 2 && cand.text[0] == '#' && cand.text[1] == 'q'
	if hasHashQ {
		return false
	}
	// Bare zsh glob qualifiers only apply at the end of a word and cannot
	// contain an unquoted '|' alternation.
	if !cand.terminal || cand.hasChoice {
		return true
	}
	// Non-wildcard bash/ksh extglob operators: !(pat), @(pat), +(pat).
	// Command substitutions and #q have already been ruled out above.
	if prefix == '!' || prefix == '@' || prefix == '+' {
		return true
	}
	// command_parsed.go renders process substitutions as `>(:)`; after `<->` or
	// `<1-9>` that synthetic placeholder cannot execute a zsh qualifier.
	if prefix == '>' && len(cand.text) == 1 && cand.text[0] == ':' && !cand.hasQuote {
		return true
	}
	// For *(...) and ?(...), any quotes or shell metacharacters force strict
	// zsh qualifier allowlist checking.
	if cand.hasQuote || cand.hasMeta {
		return false
	}
	if prefix == '*' || prefix == '?' {
		if isBracketCharClass(cand.text) {
			return true
		}
		if isPlainDottedFilename(cand.text) && !parseZshQualifiers(cand.text, true) {
			return true
		}
	}
	return false
}

// isBracketCharClass reports whether text is a single balanced bracketed
// character class such as `[a-z]`, `[0-9]`, or `[[:digit:]]`.
func isBracketCharClass(text []rune) bool {
	if len(text) < 3 || text[0] != '[' || text[len(text)-1] != ']' {
		return false
	}
	depth := 0
	for i, r := range text {
		switch r {
		case '[':
			depth++
		case ']':
			depth--
			if depth < 0 || (depth == 0 && i != len(text)-1) {
				return false
			}
		}
	}
	return depth == 0
}

// isPlainDottedFilename reports whether text is a plain dotted filename
// consisting only of ASCII letters, digits, '_', '-', and '.' with at least
// one interior '.' and no empty segments.
func isPlainDottedFilename(text []rune) bool {
	if len(text) < 3 || text[0] == '.' || text[len(text)-1] == '.' {
		return false
	}
	dots := 0
	prevDot := false
	for _, r := range text {
		switch {
		case r == '.':
			if prevDot {
				return false
			}
			dots++
			prevDot = true
		case isASCIIAlphaNum(r) || r == '_' || r == '-':
			prevDot = false
		default:
			return false
		}
	}
	return dots > 0
}

// parseZshQualifiers parses text left-to-right against an explicit allowlist
// of side-effect-free zsh glob qualifiers. Execution is linear in len(text).
// When allowExec is false (the normal policy mode), `e` and `+` qualifiers are
// strictly rejected. When allowExec is true, delimited `e` qualifiers are
// accepted solely to detect whether a plain dotted filename could still parse
// as an executable zsh qualifier chain.
func parseZshQualifiers(text []rune, allowExec bool) bool {
	if len(text) == 0 {
		return false
	}
	i := 0
	if len(text) >= 2 && text[0] == '#' && text[1] == 'q' {
		i = 2
		if i == len(text) {
			return false
		}
	}
	inModifiers := false
	groupEmpty := true
	for i < len(text) {
		r := text[i]
		if inModifiers {
			if r != ':' || i+1 >= len(text) || !isSafeHistoryModifier(text[i+1]) {
				return false
			}
			i += 2
			continue
		}
		switch r {
		case ':':
			if i+1 >= len(text) || !isSafeHistoryModifier(text[i+1]) {
				return false
			}
			inModifiers = true
			groupEmpty = false
			i += 2
		case ',':
			if groupEmpty || i+1 == len(text) {
				return false
			}
			groupEmpty = true
			i++
		case '.', '/', '@', '=', 'p', '*', // file types
			'r', 'w', 'x', 'A', 'I', 'E', 'R', 'W', 'X', 's', 'S', 't', // permissions
			'U', 'G', // effective uid/gid
			'n',                          // numeric glob sort
			'N', 'D', 'M', 'T', '^', '-': // glob flags and qualifier operators
			groupEmpty = false
			i++
		case '%':
			groupEmpty = false
			i++
			if i < len(text) && (text[i] == 'b' || text[i] == 'c') {
				i++
			}
		case 'u', 'g':
			next, ok := parseOwnerQualifier(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case 'l':
			next, ok := parseSignedNumber(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case 'L':
			next, ok := parseSizeQualifier(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case 'a', 'm', 'c':
			next, ok := parseTimeQualifier(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case 'o', 'O':
			next, ok := parseSortQualifier(text, i+1, allowExec)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case '[':
			next, ok := parseSliceQualifier(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case 'f':
			next, ok := parseModeQualifier(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		case 'e':
			if !allowExec {
				return false
			}
			next, ok := parseDelimitedExec(text, i+1)
			if !ok {
				return false
			}
			groupEmpty = false
			i = next
		default:
			return false
		}
	}
	return !groupEmpty
}

func isSafeHistoryModifier(r rune) bool {
	return r == 't' || r == 'h' || r == 'r' || r == 'e' || r == 'l' || r == 'u'
}

func isASCIIDigit(r rune) bool {
	return r >= '0' && r <= '9'
}

func isASCIIAlphaNum(r rune) bool {
	return (r >= 'a' && r <= 'z') || (r >= 'A' && r <= 'Z') || isASCIIDigit(r)
}

func isNameRune(r rune) bool {
	return r == '_' || unicode.IsLetter(r) || unicode.IsDigit(r)
}

func matchingDelimiter(open rune) rune {
	switch open {
	case '(':
		return ')'
	case '[':
		return ']'
	case '{':
		return '}'
	case '<':
		return '>'
	default:
		return open
	}
}

func isSafeQualifierDelimiter(r rune) bool {
	return !isNameRune(r) && !unicode.IsSpace(r) && r != '$' && r != '`'
}

func parseOwnerQualifier(text []rune, i int) (int, bool) {
	if i >= len(text) {
		return 0, false
	}
	if isASCIIDigit(text[i]) {
		for i < len(text) && isASCIIDigit(text[i]) {
			i++
		}
		return i, true
	}
	delim := text[i]
	if !isSafeQualifierDelimiter(delim) {
		return 0, false
	}
	closing := matchingDelimiter(delim)
	i++
	start := i
	for i < len(text) && text[i] != closing {
		r := text[i]
		if !isASCIIAlphaNum(r) && r != '_' && r != '-' && r != '.' {
			return 0, false
		}
		i++
	}
	if i == start || i >= len(text) || text[i] != closing {
		return 0, false
	}
	return i + 1, true
}

func parseSignedNumber(text []rune, i int) (int, bool) {
	if i < len(text) && (text[i] == '+' || text[i] == '-') {
		i++
	}
	start := i
	for i < len(text) && isASCIIDigit(text[i]) {
		i++
	}
	if i == start {
		return 0, false
	}
	return i, true
}

func parseSizeQualifier(text []rune, i int) (int, bool) {
	if i < len(text) && strings.ContainsRune("kKmMpPgGtTbB", text[i]) {
		i++
	}
	return parseSignedNumber(text, i)
}

func parseTimeQualifier(text []rune, i int) (int, bool) {
	if i < len(text) && strings.ContainsRune("Mwhmsd", text[i]) {
		i++
	}
	return parseSignedNumber(text, i)
}

func parseSortQualifier(text []rune, i int, allowExec bool) (int, bool) {
	if i >= len(text) {
		return 0, false
	}
	switch text[i] {
	case 'n', 'L', 'l', 'a', 'm', 'c', 'd', 'N':
		return i + 1, true
	case 'e':
		if i+1 == len(text) {
			return i + 1, true
		}
		if allowExec {
			return parseDelimitedExec(text, i+1)
		}
		return 0, false
	default:
		return 0, false
	}
}

func parseSliceQualifier(text []rune, i int) (int, bool) {
	next, ok := parseSliceIndex(text, i)
	if !ok {
		return 0, false
	}
	i = next
	if i < len(text) && text[i] == ',' {
		next, ok = parseSliceIndex(text, i+1)
		if !ok {
			return 0, false
		}
		i = next
	}
	if i >= len(text) || text[i] != ']' {
		return 0, false
	}
	return i + 1, true
}

func parseSliceIndex(text []rune, i int) (int, bool) {
	if i < len(text) && text[i] == '-' {
		i++
	}
	start := i
	for i < len(text) && isASCIIDigit(text[i]) {
		i++
	}
	if i == start {
		return 0, false
	}
	return i, true
}

func parseModeQualifier(text []rune, i int) (int, bool) {
	if i >= len(text) {
		return 0, false
	}
	if isOctalDigit(text[i]) || ((text[i] == '+' || text[i] == '-' || text[i] == '=') && i+1 < len(text) && isOctalDigit(text[i+1])) {
		if text[i] == '+' || text[i] == '-' || text[i] == '=' {
			i++
		}
		for i < len(text) && isOctalDigit(text[i]) {
			i++
		}
		return i, true
	}
	delim := text[i]
	if !isSafeQualifierDelimiter(delim) {
		return 0, false
	}
	closing := matchingDelimiter(delim)
	i++
	start := i
	for i < len(text) && text[i] != closing {
		if !strings.ContainsRune("ugoarwxstX=+-,01234567", text[i]) {
			return 0, false
		}
		i++
	}
	if i == start || i >= len(text) || text[i] != closing {
		return 0, false
	}
	return i + 1, true
}

func isOctalDigit(r rune) bool {
	return r >= '0' && r <= '7'
}

func parseDelimitedExec(text []rune, i int) (int, bool) {
	if i >= len(text) {
		return 0, false
	}
	closing := matchingDelimiter(text[i])
	for j := i + 1; j < len(text); j++ {
		if text[j] == closing {
			return j + 1, true
		}
	}
	return 0, false
}

func isWordContinuation(runes []rune, i int) bool {
	r := runes[i]
	if r == '\\' {
		return i+1 < len(runes) && runes[i+1] != '\n'
	}
	return unicode.IsLetter(r) || unicode.IsDigit(r) || strings.ContainsRune("._-*/?[(#", r)
}

// patternQualifiers scans runes up to the matching closing ')' and returns the
// unquoted qualifier candidate and metadata. ok is false when runes cannot be
// a parenthesized suffix (e.g. empty, unclosed, or split by unquoted space).
func patternQualifiers(runes []rune) (qualifierCandidate, bool) {
	var cand qualifierCandidate
	quote, depth := rune(0), 0
	for i := 0; i < len(runes); {
		next, now, handled := shellQuoteStep(runes, i, quote)
		if handled {
			cand.hasQuote = true
			switch {
			case now != quote && now != 0:
			case next == i+2 && quote != ansiCQuote && now == quote && runes[i+1] == '\n': // line continuation
			case now == quote && (quote != 0 || next == i+2):
				r := runes[next-1]
				if strings.ContainsRune(" \t\n;&|<>$`", r) {
					cand.hasMeta = true
				}
				cand.text = append(cand.text, r)
			}
			quote, i = now, next
			continue
		}
		r := runes[i]
		i++
		switch {
		case r == '`' || (r == '$' && i < len(runes) && runes[i] == '('):
			cand.hasSub = true
			cand.hasMeta = true
			return cand, true
		case r == '$':
			cand.hasMeta = true
			cand.text = append(cand.text, '$')
			end, ends := afterVariable(runes, i)
			if !ends {
				cand.hasSub = true
				return cand, true
			}
			i = end
		case quote == 0 && r == '(':
			depth++
			cand.text = append(cand.text, r)
		case quote == 0 && r == ')':
			if depth > 0 {
				depth--
				cand.text = append(cand.text, r)
				continue
			}
			cand.terminal = i >= len(runes) || !isWordContinuation(runes, i)
			return cand, len(cand.text) > 0
		case quote == 0 && unicode.IsSpace(r):
			return qualifierCandidate{}, false
		default:
			if quote == 0 && r == '|' {
				cand.hasChoice = true
			}
			if strings.ContainsRune(" \t\n;&|<>", r) {
				cand.hasMeta = true
			}
			cand.text = append(cand.text, r)
		}
	}
	return qualifierCandidate{}, false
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
