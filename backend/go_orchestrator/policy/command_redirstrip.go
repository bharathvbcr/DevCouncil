package policy

import (
	"strings"
	"unicode/utf8"
)

// withoutRedirections returns text with every redirection the shell would
// perform removed, as the shell reads the words of a simple command: a
// redirection — optional descriptor digits or a bash `{name}`, an operator
// among < > >> >| <> <& >& << <<- <<< and, in bash, &> &>>, then its target
// word, attached or separate — may stand anywhere in a command, before the
// command name or between any two words, and is not one of its words. The
// rules that find a command's name and subcommand by position read this text
// beside the line, so `git 2>&1 push`, `gh >/dev/null pr merge 5` and
// `</dev/null devcouncil review record` are read as the commands they run.
//
// Quoting is honoured through shellQuoteStep: `'>'`, `">"` and `\>` are
// literal characters, not operators. `<(` and `>(` are process
// substitutions, not redirections, and are left in place. A heredoc body is
// data, not words: after a `<<` operator the lines up to its delimiter are
// dropped. bash selects bash's reading of `&>`; otherwise `&` ends the command
// as sh reads it and the `>` after it starts a redirection of the next one.
//
// The result is an extra reading for rules that only refuse. It is never a
// replacement for the line: a target the scan misjudges can only drop words
// from this reading, never from the line as written.
func withoutRedirections(text string, bash bool) string {
	// Every redirection, heredoc and process substitution starts at a `<` or
	// a `>`, and without one the scan below copies each rune it reads, so the
	// result is the text itself whenever re-encoding its runes leaves it
	// unchanged (valid UTF-8).
	if !strings.ContainsAny(text, "<>") && utf8.ValidString(text) {
		return text
	}
	return withoutRedirectionsScan(text, bash)
}

// withoutRedirectionsScan is withoutRedirections without its shortcut.
func withoutRedirectionsScan(text string, bash bool) string {
	runes := []rune(text)
	n := len(runes)
	out := make([]rune, 0, n)
	quote := rune(0)
	inWord := false
	wordStart := 0
	var heredocs []heredocDelimiter
	for i := 0; i < n; {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			if !inWord {
				inWord, wordStart = true, len(out)
			}
			out = append(out, runes[i:next]...)
			quote = nq
			i = next
			continue
		}
		r := runes[i]
		if quote != 0 {
			out = append(out, r)
			i++
			continue
		}
		switch {
		case r == '\n':
			out = append(out, r)
			inWord = false
			i++
			if len(heredocs) > 0 {
				i = skipHeredocBodies(runes, i, heredocs)
				heredocs = nil
			}
			continue
		case r == ' ' || r == '\t' || r == '\r' || r == ';' || r == '|' || r == '(' || r == ')':
			out = append(out, r)
			inWord = false
			i++
			continue
		case r == '&' && i+1 < n && runes[i+1] == '&':
			// `&&` is one operator: its second `&` does not start `&>`.
			out = append(out, r, r)
			inWord = false
			i += 2
			continue
		case r == '&' && !(bash && i+1 < n && runes[i+1] == '>'):
			out = append(out, r)
			inWord = false
			i++
			continue
		case (r == '<' || r == '>') && i+1 < n && runes[i+1] == '(':
			// Process substitution: a word, not a redirection.
			if !inWord {
				inWord, wordStart = true, len(out)
			}
			out = append(out, r)
			i++
			continue
		case r == '<' || r == '>' || r == '&':
			if inWord && redirectionDescriptorWord(out[wordStart:]) {
				out = out[:wordStart]
			}
			opEnd, heredoc, stripTabs := redirectionOperatorEnd(runes, i)
			j := opEnd
			for j < n && (runes[j] == ' ' || runes[j] == '\t') {
				j++
			}
			targetEnd := redirectionTargetEnd(runes, j)
			if heredoc && targetEnd > j {
				heredocs = append(heredocs, heredocDelimiter{
					word:      shellDequote(string(runes[j:targetEnd])),
					stripTabs: stripTabs,
				})
			}
			if targetEnd == j {
				// No target in this command (`>` before `;` or the end): only
				// the operator goes.
				targetEnd = opEnd
			}
			out = append(out, ' ')
			inWord = false
			i = targetEnd
			continue
		}
		if !inWord {
			inWord, wordStart = true, len(out)
		}
		out = append(out, r)
		i++
	}
	return string(out)
}

type heredocDelimiter struct {
	word      string
	stripTabs bool
}

// redirectionDescriptorWord reports whether the unquoted text right before a
// redirection operator is its descriptor: digits (`2>`) or a bash `{name}`.
// Anything else (`git>x`) is a word of its own that the operator ends.
func redirectionDescriptorWord(word []rune) bool {
	if len(word) == 0 {
		return false
	}
	digits := true
	for _, r := range word {
		if r < '0' || r > '9' {
			digits = false
			break
		}
	}
	if digits {
		return true
	}
	if len(word) < 3 || word[0] != '{' || word[len(word)-1] != '}' {
		return false
	}
	for k, r := range word[1 : len(word)-1] {
		if !(r == '_' || r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || k > 0 && r >= '0' && r <= '9') {
			return false
		}
	}
	return true
}

// redirectionOperatorEnd returns the index after the redirection operator at
// runes[i], and whether it introduces a heredoc (with `<<-`, whether leading
// tabs are stripped from its lines).
func redirectionOperatorEnd(runes []rune, i int) (end int, heredoc, stripTabs bool) {
	n := len(runes)
	at := func(k int, r rune) bool { return k < n && runes[k] == r }
	switch runes[i] {
	case '&': // bash &> and &>>
		end = i + 2
		if at(end, '>') {
			end++
		}
		return end, false, false
	case '<':
		switch {
		case at(i+1, '<') && at(i+2, '<'):
			return i + 3, false, false
		case at(i+1, '<') && at(i+2, '-'):
			return i + 3, true, true
		case at(i+1, '<'):
			return i + 2, true, false
		case at(i+1, '>') || at(i+1, '&'):
			return i + 2, false, false
		}
		return i + 1, false, false
	default: // '>'
		if at(i+1, '>') || at(i+1, '&') || at(i+1, '|') {
			return i + 2, false, false
		}
		return i + 1, false, false
	}
}

// redirectionTargetEnd returns the index after the target word starting at
// runes[i]: quoted spans, backslash escapes and $( … ), ${ … } and backtick
// spans are part of it, and it ends at unquoted whitespace or an operator
// character. It returns i when no word starts there.
func redirectionTargetEnd(runes []rune, i int) int {
	n := len(runes)
	quote := rune(0)
	j := i
	for j < n {
		if next, nq, handled := shellQuoteStep(runes, j, quote); handled {
			quote = nq
			j = next
			continue
		}
		r := runes[j]
		if quote == 0 && strings.ContainsRune(" \t\r\n;&|()<>", r) {
			break
		}
		if (r == '$' && j+1 < n && (runes[j+1] == '(' || runes[j+1] == '{')) || r == '`' {
			j = skipBalancedExpansion(runes, j)
			continue
		}
		j++
	}
	return j
}

// skipBalancedExpansion returns the index after the $( … ), ${ … } or
// backtick span at runes[i], or len(runes) when it is not closed.
func skipBalancedExpansion(runes []rune, i int) int {
	n := len(runes)
	if runes[i] == '`' {
		for j := i + 1; j < n; j++ {
			if runes[j] == '\\' {
				j++
				continue
			}
			if runes[j] == '`' {
				return j + 1
			}
		}
		return n
	}
	open, closer := runes[i+1], ')'
	if open == '{' {
		closer = '}'
	}
	depth := 0
	quote := rune(0)
	for j := i + 1; j < n; {
		if next, nq, handled := shellQuoteStep(runes, j, quote); handled {
			quote = nq
			j = next
			continue
		}
		if quote == 0 {
			switch runes[j] {
			case open:
				depth++
			case closer:
				depth--
				if depth == 0 {
					return j + 1
				}
			}
		}
		j++
	}
	return n
}

// skipHeredocBodies returns the index after the bodies of the heredocs whose
// lines start at runes[i], one body per delimiter in order. A body with no
// closing line runs to the end of the text.
func skipHeredocBodies(runes []rune, i int, delimiters []heredocDelimiter) int {
	n := len(runes)
	for _, d := range delimiters {
		for i < n {
			end := i
			for end < n && runes[end] != '\n' {
				end++
			}
			line := string(runes[i:end])
			if d.stripTabs {
				line = strings.TrimLeft(line, "\t")
			}
			i = end
			if i < n {
				i++
			}
			if line == d.word {
				break
			}
		}
	}
	return i
}

// redirectionReadings returns the readings of one command line that the
// rules finding a command by its position read: the line as written, the
// line with its redirections removed as sh and as bash read it, and each of
// those with its substitutions cut to `$_` (withoutSubstitutions), so the
// words inside `-R $(echo o/r)` are not read as the subcommand after it.
// The redirections are also removed from the line with its continuations
// joined (withoutLineContinuations), so `git 2>&1 \<newline>push` and
// `gh \<newline>2>&1 pr merge` are read as the commands the shell runs.
// Duplicates are dropped.
func redirectionReadings(text string) []string {
	readings := []string{text}
	add := func(v string) {
		for _, have := range readings {
			if have == v {
				return
			}
		}
		readings = append(readings, v)
	}
	// The skipped calls below are the ones whose result is already a reading,
	// so add would drop it: the bash reading differs from the sh one only at
	// an `&>`, the joined line differs from the line only at a backslash (and
	// its runes are the line's otherwise), and withoutSubstitutions returns
	// its input, or nothing, when there is no span for it to cut.
	add(withoutRedirections(text, false))
	if strings.Contains(text, "&>") {
		add(withoutRedirections(text, true))
	}
	if strings.ContainsRune(text, '\\') {
		if joined := withoutLineContinuations(text); joined != text {
			add(withoutRedirections(joined, false))
			if strings.Contains(joined, "&>") {
				add(withoutRedirections(joined, true))
			}
		}
	}
	for _, r := range append([]string(nil), readings...) {
		if !mayHoldSubstitution(r) {
			continue
		}
		if cut, ok := withoutSubstitutions(r); ok {
			add(cut)
		}
	}
	return readings
}

// mayHoldSubstitution reports whether withoutSubstitutions could return
// anything but text itself: every span it cuts starts at a `$`, a backtick,
// `<(` or `>(`, and without one it copies each rune it reads, which leaves
// valid UTF-8 unchanged.
func mayHoldSubstitution(text string) bool {
	return strings.ContainsAny(text, "$`") || strings.Contains(text, "<(") ||
		strings.Contains(text, ">(") || !utf8.ValidString(text)
}

// computedGitSubcommand reports whether a git invocation in command position
// has a subcommand word the shell computes: the first word after `git` and
// its global options is not literal (literalShellWord) — `git ${x:-push}`,
// `git $(echo push)`, “git `echo push` “, `git p$(echo)ush`. Which git
// command runs is not in the line, so it may be a push. Redirections between
// the words are stepped over.
func computedGitSubcommand(text string) bool {
	// A word is not literal only through an expansion character, `$'…'` or a
	// leading `~` (literalShellWord), and shellWords reads every one of them
	// from a character of the line.
	if !strings.ContainsAny(text, "$`{}*?[~") {
		return false
	}
	return computedGitSubcommandScan(text)
}

// computedGitSubcommandScan is computedGitSubcommand without its shortcut.
func computedGitSubcommandScan(text string) bool {
	for _, segments := range [][]string{commandSegments(text), bashCommandSegments(text)} {
		for _, segment := range segments {
			words := shellWords(segment)
			at := peelCommand(words).at
			if at < 0 || !isGitWord(strings.TrimLeft(words[at].text, "({")) {
				continue
			}
			if sub, ok := subcommandAfterGitOptions(words, at+1); ok && !literalShellWord(sub) {
				return true
			}
		}
	}
	return false
}

// subcommandAfterGitOptions returns the first word from words[i] on that is
// neither a git global option (with its value) nor a redirection (with its
// target).
func subcommandAfterGitOptions(words []shellWord, i int) (shellWord, bool) {
	for i < len(words) {
		w := words[i]
		if !w.quotedHead {
			if targetNext, isRedirect := redirectionPrefix(w.text); isRedirect {
				i++
				if targetNext {
					i++
				}
				continue
			}
			if strings.HasPrefix(w.text, "&>") {
				i++
				if w.text == "&>" || w.text == "&>>" {
					i++
				}
				continue
			}
		}
		if w.text == "--" || w.text == "-" || !strings.HasPrefix(w.text, "-") {
			return w, true
		}
		_, _, _, i = stepGitGlobalOption(words, i)
	}
	return shellWord{}, false
}

// commandSegmentReadings returns the commands of a line for the rules that
// find a guarded binary and its subcommand by position: every command as sh
// and as bash split the line, each in every redirectionReadings reading, so a
// redirection before the command name or between two of its words does not
// move the name or the subcommand. Duplicates are dropped.
func commandSegmentReadings(text string) []string {
	var out []string
	seen := map[string]bool{}
	for _, segments := range [][]string{commandSegments(text), bashCommandSegments(text)} {
		for _, segment := range segments {
			for _, reading := range redirectionReadings(segment) {
				if !seen[reading] {
					seen[reading] = true
					out = append(out, reading)
				}
			}
		}
	}
	return out
}

// commandSegmentWords is commandSegmentReadings(text) with each reading split
// into words (shellWords).
func commandSegmentWords(text string) [][]shellWord {
	readings := commandSegmentReadings(text)
	out := make([][]shellWord, len(readings))
	for i, reading := range readings {
		out[i] = shellWords(reading)
	}
	return out
}

// clauseSegments holds the words of one clause's commandSegmentReadings, and
// of the clause with every backslash read as a path separator, for the
// harness-only and remote pull-request rules: both read exactly those words of
// the same clause, so each is split once, when first asked for. The words are
// shared and only read, never modified.
type clauseSegments struct {
	clause         string
	plain, slashed [][]shellWord
	havePlain      bool
	haveSlashed    bool
}

func newClauseSegments(clause string) *clauseSegments {
	return &clauseSegments{clause: clause}
}

func (c *clauseSegments) hasBackslash() bool { return strings.Contains(c.clause, `\`) }

func (c *clauseSegments) words() [][]shellWord {
	if !c.havePlain {
		c.plain, c.havePlain = commandSegmentWords(c.clause), true
	}
	return c.plain
}

func (c *clauseSegments) slashedWords() [][]shellWord {
	if !c.haveSlashed {
		c.slashed, c.haveSlashed = commandSegmentWords(strings.ReplaceAll(c.clause, `\`, "/")), true
	}
	return c.slashed
}

// wholeLineRefusal reads a line SplitCommandChain cut into several clauses
// once more as one line, with the rules that find a guarded command by
// position: git safety's refusals, the harness-only rule and the remote
// pull-request mutation rule. SplitCommandChain cuts at the `|` of `>|` and
// the `&` of `<&`, which are parts of a redirection, so `git >|log push`
// reached those rules as `git >` and `log push`. The segmenters these rules
// use know both operators. It only adds a refusal; the clauses are still
// judged one by one and the most important refusal wins.
func (g CommandGate) wholeLineRefusal(command, taskID string) (Decision, bool) {
	if !g.HardRules {
		return Decision{}, false
	}
	line := collapseSpaces(command)
	// The three rules read the segment words of the line once between them.
	clause := newClauseSegments(command)
	if d, fired := gitSafetyAt(line, taskID, 0, clause); fired && d.Action == Deny {
		return g.noteHardRules(d), true
	}
	if reason := harnessOnlyViolationOf(clause); reason != "" {
		return g.noteHardRules(deny(RuleCommandHarnessOnly, reason, line, taskID)), true
	}
	if reason := remotePrMutationViolation(clause); reason != "" {
		return g.noteHardRules(deny(RuleCommandRemotePrMutation, reason, line, taskID)), true
	}
	return Decision{}, false
}

// withoutLineContinuations returns text with its line continuations removed,
// as the shell removes them before it splits words: a backslash before a
// newline, unquoted or inside double quotes, and both characters vanish. A
// line the gate has collapsed (collapseSpaces) holds a continuation as a
// backslash before a space, which is removed too; read literally that is an
// escaped space, so this is an extra reading that can only add a refusal.
// Inside single quotes and $'…' a backslash is not a continuation.
func withoutLineContinuations(text string) string {
	runes := []rune(text)
	n := len(runes)
	out := make([]rune, 0, n)
	quote := rune(0)
	for i := 0; i < n; {
		r := runes[i]
		if (quote == 0 || quote == '"') && r == '\\' && i+1 < n &&
			(runes[i+1] == '\n' || runes[i+1] == ' ' || runes[i+1] == '\t') {
			i += 2
			continue
		}
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			out = append(out, runes[i:next]...)
			quote = nq
			i = next
			continue
		}
		out = append(out, r)
		i++
	}
	return string(out)
}
