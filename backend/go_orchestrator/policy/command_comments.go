package policy

import (
	"slices"
	"strings"
)

// commentReadings returns the lines the gate judges beside line because of what
// a `#` in it may mean to the shell: line without its comments, as bash and as
// zsh find them, and line with each `#` in a substitution as the text it is to
// an interactive zsh, which reads no comments. A `#` that begins none is written
// as `\#` where a scanner of the ladder would take it for one. A reading that
// says nothing new is left out, so most lines have none.
//
// They also say what else those scanners do not see: a line that goes on after a
// backslash is one line (joinLines), `((` that is no arithmetic is two brackets,
// and the `&` of `\>&` ends a command.
//
// The scanners of the ladder take the text of a comment for words. That is
// harmless until it holds a quote: `echo a # it's` opened one that hid the next
// line from every rung. Teaching each of them where a comment begins would
// trade one hole for another, because the two shells do not agree on it and a
// `#` taken for a comment by mistake hides what stands behind it. So line is
// still judged as it is written, and what these readings find is added to that.
//
// complete is false when the line has more nested arithmetic than is read
// (arithmeticLookahead); the caller refuses it.
func commentReadings(line string) (readings []string, complete bool) {
	if !strings.ContainsAny(line, "#`") && !strings.Contains(line, "((") &&
		!strings.Contains(line, "\\\n") && !strings.Contains(line, `\>`) && !strings.Contains(line, `\<`) {
		return nil, true
	}
	complete = true
	for _, shell := range []shellDialect{bashComments, zshComments, noComments} {
		joined, whole := joinLines(line, shell)
		runes := []rune(joined)
		r := lineReader{runes: runes, shell: shell, lookahead: arithmeticLookahead(len(runes))}
		text := r.read()
		complete = complete && whole && r.lookahead >= 0
		if text != line && strings.TrimSpace(text) != "" && !slices.Contains(readings, text) {
			readings = append(readings, text)
		}
	}
	return readings, complete
}

// maxJoins is how often a line is read to join it. Each time may show a
// construct that was cut in two, and with it more to join.
const maxJoins = 8

// joinLines is line without the backslashes that end a line and the new lines
// behind them, which the shell takes out before it reads anything else, except
// in single quotes and in comments: `$\` and `(cat .env)` on the next line are a
// substitution. whole is false when there is still something to join.
func joinLines(line string, shell shellDialect) (joined string, whole bool) {
	for range maxJoins {
		if !strings.Contains(line, "\\\n") {
			return line, true
		}
		runes := []rune(line)
		r := lineReader{runes: runes, shell: shell, joins: true, lookahead: arithmeticLookahead(len(runes))}
		joined := r.read()
		if r.lookahead < 0 {
			return line, false
		}
		if joined == line {
			return line, true
		}
		line = joined
	}
	return line, false
}

// arithmeticLookahead is how many characters of a line of n are read ahead, over
// all of it, to tell arithmetic from a subshell. Each level of nesting reads what
// is in it twice more, and the ladder refuses more than maxSubstitutionDepth.
func arithmeticLookahead(n int) int { return 2*(maxSubstitutionDepth+1)*n + 4096 }

// shellDialect is a shell as far as it matters to a comment.
type shellDialect int

const (
	bashComments shellDialect = iota
	zshComments
	// noComments is an interactive zsh.
	noComments
)

// lineReader writes a line out again as one shell reads it (commentReadings).
type lineReader struct {
	runes []rune
	shell shellDialect
	// lookahead is what is left of arithmeticLookahead.
	lookahead int
	// joins is whether the line is only written out joined (joinLines).
	joins bool

	at  int
	out strings.Builder
	// now is the construct at stands in, and open the ones around it.
	now  readFrame
	open []readFrame
	// spans is how many of them the ladder's bracket scanner reads
	// (matchParens), which has its own idea of what is a comment.
	spans int
	// nested is how many backtick spans hold this text.
	nested int
	// whole is the length of out up to the last line that ended with nothing open.
	whole int
}

// readFrame is a construct of the shell and where the reader is in it.
type readFrame struct {
	kind frameKind
	// quote is the quote state, and words and wordAt where the current command
	// and word stand.
	quote  rune
	words  clauseWords
	wordAt int
	// depth counts the brackets of an expression that are open.
	depth int
	// last is the word in front of the current one, or the end of it.
	last string
	// assigns is whether the command so far is nothing but assignments, and lists
	// whether it is the head of a loop over words or of a `case`.
	assigns, lists bool
	// from is where the frame's text begins in lineReader.out, and cut whether a
	// comment was taken out of it.
	from int
	cut  bool
	// span is whether the frame counts in lineReader.spans.
	span bool
	// inDouble is whether a `${` stands in double quotes, where a single quote
	// is text.
	inDouble bool
}

type frameKind int

const (
	// frameCommands is a line, or what a substitution or subshell holds.
	frameCommands frameKind = iota
	frameSubshell
	// frameFunsub is `${ command; }`, of bash 5.3. To the shells before it that is
	// a parameter nobody can have, and so it is read for zsh.
	frameFunsub
	// frameArray is the list of `a=(…)`, or a group in `[[ … ]]`.
	frameArray
	// frameGlob is a bracket within a word.
	frameGlob
	// frameArithmetic is `((…))` and frameIndex `$[…]`.
	frameArithmetic
	frameIndex
	// frameParameter is `${…}`.
	frameParameter
)

// holdsCommands reports whether a `#` that begins a word is a comment there.
func (k frameKind) holdsCommands() bool { return k <= frameArray }

// closer is what ends a frame of this kind.
func (k frameKind) closer() string {
	switch k {
	case frameFunsub, frameParameter:
		return "}"
	case frameArithmetic:
		return "))"
	case frameIndex:
		return "]"
	}
	return ")"
}

func (r *lineReader) read() string {
	r.now.words.tests = true
	for r.at < len(r.runes) {
		if r.stepQuote() {
			continue
		}
		c := r.runes[r.at]
		switch {
		case r.openExpansion(c):
		case r.now.quote != 0:
			r.write(1)
		case c == '#':
			r.hash()
		case r.now.kind == frameParameter:
			r.closeAt(c == '}')
		case r.now.kind == frameArithmetic, r.now.kind == frameIndex, r.now.kind == frameGlob:
			r.expression(c)
		default:
			r.command(c)
		}
	}
	switch {
	case r.joins:
	case r.nested > 0:
		r.closeAll()
	case r.shell == noComments && (len(r.open) > 0 || r.now.quote != 0):
		// This shell never gets to the end of the last command, and runs what
		// stands in front of it.
		return r.out.String()[:r.whole]
	}
	return r.out.String()
}

// closeAll ends what a backtick span leaves open. The shell cuts the span out
// before it reads it, so a quote ends with it; the scanners of the ladder would
// take it for one that goes on behind.
func (r *lineReader) closeAll() {
	for {
		switch r.now.quote {
		case 0:
		case ansiCQuote:
			r.out.WriteByte('\'')
		default:
			r.out.WriteRune(r.now.quote)
		}
		if len(r.open) == 0 {
			r.fillEmpty()
			return
		}
		r.out.WriteString(r.now.kind.closer())
		r.pop()
	}
}

// fillEmpty puts a command that does nothing in place of commands that were
// nothing but a comment: to run none is no fault, and the ladder refuses an empty
// command.
func (r *lineReader) fillEmpty() {
	if r.now.cut && strings.TrimSpace(r.out.String()[r.now.from:]) == "" {
		r.out.WriteByte(':')
	}
}

// write copies the next n characters.
func (r *lineReader) write(n int) {
	n = min(n, len(r.runes)-r.at)
	r.out.WriteString(string(r.runes[r.at : r.at+n]))
	r.at += n
}

// peek reports whether text stands at offset from here.
func (r *lineReader) peek(offset int, text string) bool {
	from := r.at + offset
	for i, c := range []rune(text) {
		if from+i >= len(r.runes) || r.runes[from+i] != c {
			return false
		}
	}
	return true
}

// push begins a construct whose opening is n characters long.
func (r *lineReader) push(frame readFrame, n int) {
	r.write(n)
	r.open = append(r.open, r.now)
	if frame.span {
		r.spans++
	}
	frame.words.tests, frame.wordAt, frame.from = true, r.at, r.out.Len()
	r.now = frame
}

// pop goes back to the construct around this one.
func (r *lineReader) pop() {
	if r.now.span {
		r.spans--
	}
	r.now = r.open[len(r.open)-1]
	r.open = r.open[:len(r.open)-1]
}

// stepQuote copies one step of the quoting grammar (shellQuoteStep).
func (r *lineReader) stepQuote() bool {
	if r.now.inDouble && r.now.quote == 0 && (r.peek(0, "'") || r.peek(0, "$'")) {
		r.write(1)
		return true
	}
	next, quote, handled := shellQuoteStep(r.runes, r.at, r.now.quote)
	if !handled {
		return false
	}
	if (r.now.quote == 0 || r.now.quote == '"') && r.peek(0, "\\\n") {
		if r.at == r.now.wordAt {
			r.now.wordAt = next // the word has yet to begin
		}
		r.at = next
		return true
	}
	r.write(next - r.at)
	r.now.quote = quote
	return true
}

// maxNestedBackticks bounds the backtick spans read within one another. Each
// takes twice the backslashes of the one around it.
const maxNestedBackticks = 8

// backtick copies a backtick span, which holds a line of its own: the shell takes
// it out, undoes its escapes (unescapeBacktick) and reads the result.
func (r *lineReader) backtick() {
	raw, next, err := scanBacktickSpan(r.runes, r.at)
	if err != nil {
		r.write(1)
		return
	}
	if r.nested >= maxNestedBackticks {
		r.lookahead = -1
		r.write(next - r.at)
		return
	}
	line := unescapeBacktick(raw, r.now.quote != 0 || r.now.inDouble)
	inner := lineReader{runes: []rune(line), shell: r.shell, lookahead: r.lookahead, nested: r.nested + 1, joins: r.joins}
	text := inner.read()
	r.lookahead = inner.lookahead
	if text == line {
		r.write(next - r.at)
		return
	}
	r.out.WriteString("`" + strings.NewReplacer(`\`, `\\`, "`", "\\`").Replace(text) + "`")
	r.at = next
}

// openExpansion begins an expansion that also stands in double quotes, or a
// process substitution.
func (r *lineReader) openExpansion(c rune) bool {
	switch {
	case c == '`':
		r.backtick()
	case c == '$' && r.peek(1, "(("):
		if arithmetic, _ := r.arithmetic(r.at + 1); arithmetic {
			r.push(readFrame{kind: frameArithmetic, span: true}, 3)
		} else {
			r.push(readFrame{kind: frameCommands, span: true}, 2)
		}
	case c == '$' && r.peek(1, "("):
		r.push(readFrame{kind: frameCommands, span: true}, 2)
	case c == '$' && r.shell == bashComments &&
		(r.peek(1, "{ ") || r.peek(1, "{\t") || r.peek(1, "{\n") || r.peek(1, "{|")):
		r.push(readFrame{kind: frameFunsub}, 3)
	case c == '$' && r.peek(1, "{"):
		r.push(readFrame{kind: frameParameter, inDouble: r.now.quote != 0 || r.now.inDouble}, 2)
	case c == '$' && r.peek(1, "["):
		r.push(readFrame{kind: frameIndex}, 2)
	case (c == '<' || c == '>') && r.now.quote == 0 && r.now.kind.holdsCommands() && r.peek(1, "("):
		r.push(readFrame{kind: frameCommands, span: true}, 2)
	default:
		return false
	}
	return true
}

// arithmetic reports whether the two brackets that open at i close as
// arithmetic does (parenSpan), and paired whether a scanner of the ladder may
// take them for it. The shell looks for that before it reads any of it as a
// command, so what looks like a comment is none to it, except that bash 3.2 skips
// one while it looks in double quotes. Its reading takes such a span for
// commands, and that of zsh for arithmetic.
func (r *lineReader) arithmetic(i int) (arithmetic, paired bool) {
	closes := func(comments bool) parenSpan {
		if r.lookahead < 0 {
			return parenSpan{}
		}
		span, err := matchParens(r.runes, i, comments)
		if err != nil {
			r.lookahead -= len(r.runes) - i
			return parenSpan{}
		}
		r.lookahead -= span.close - i
		return span
	}
	text := closes(false)
	if text.arithmetic && r.shell != bashComments {
		return true, true
	}
	commands := closes(true)
	return text.arithmetic && commands.arithmetic, text.paired || commands.paired
}

// hash reads a `#` outside of quotes.
func (r *lineReader) hash() {
	comment := r.now.kind.holdsCommands() && (r.at == r.now.wordAt || r.endsBeforeHash())
	if comment && r.shell != noComments {
		r.endWord()
		length := slices.Index(r.runes[r.at:], '\n')
		if length < 0 {
			length = len(r.runes) - r.at
		}
		if r.joins {
			r.write(length)
		} else {
			r.at += length
			r.now.cut = true
		}
		r.now.wordAt = r.at
		return
	}
	skipped := !comment || r.spans > 0 // what a scanner of the ladder skips from here
	if skipped && !r.joins && r.at > 0 && isShellCommentBoundary(r.runes[r.at-1]) {
		r.out.WriteByte('\\')
	}
	r.write(1)
}

// longestName is a name anyone uses, and a bound on the work for the others.
const longestName = 256

// endsBeforeHash reports whether the word in front of a `#` is one that ends
// there: in zsh the `{` that begins a list, in bash the `-` that closes a
// descriptor.
func (r *lineReader) endsBeforeHash() bool {
	word := r.word()
	switch r.shell {
	case zshComments:
		return !r.now.words.plain && len(word) <= longestName && strings.Trim(string(word), "{") == ""
	case bashComments:
		end := string(word[max(0, len(word)-3):])
		if end == "-" {
			end = r.now.last + end
		}
		return strings.HasSuffix(end, "<&-") || strings.HasSuffix(end, ">&-")
	}
	return false
}

// closeAt copies a character, which ends the construct when ends is set.
func (r *lineReader) closeAt(ends bool) {
	r.write(1)
	if ends && len(r.open) > 0 {
		r.pop()
	}
}

// expression reads a character of an expression or of a pattern.
func (r *lineReader) expression(c rune) {
	opens, closes := '(', ')'
	if r.now.kind == frameIndex {
		opens, closes = '[', ']'
	}
	switch {
	case c == opens:
		r.now.depth++
	case c == closes && r.now.depth > 0:
		r.now.depth--
	case c == closes && r.now.kind == frameArithmetic:
		r.write(2)
		dollar := r.now.span
		r.pop()
		if !dollar {
			r.beginCommand()
		}
		return
	case c == closes:
		r.closeAt(true)
		return
	}
	r.write(1)
}

// beginCommand notes that a command may begin here.
func (r *lineReader) beginCommand() {
	r.now.wordAt = r.at
	r.now.words.next()
	r.now.last, r.now.assigns, r.now.lists = "", false, false
}

// command reads a character between the words of a command, or of one.
func (r *lineReader) command(c rune) {
	switch {
	case c == '(':
		r.openBracket()
	case c == ')':
		r.closeBracket()
	case c == '}' && r.now.kind == frameFunsub && r.at == r.now.wordAt && !r.now.words.plain:
		r.closeAt(true)
	case c == ' ' || c == '\t' || c == '\n' && r.now.words.inTest:
		r.endWord()
		r.write(1)
		r.now.wordAt = r.at
	case c == '[' && r.shell == bashComments && r.namesArray():
		r.push(readFrame{kind: frameIndex}, 1) // the element of an array
	case strings.ContainsRune(";&|\n", c) && !r.redirects():
		r.endWord()
		if isRedirection(r.runes, r.at) {
			r.out.WriteByte(' ') // so that the ladder ends the command here as well
		}
		r.write(1)
		if c == '&' && r.shell == zshComments && r.peek(0, "!") {
			r.write(1)
		}
		r.beginCommand()
		if c == '\n' && len(r.open) == 0 {
			r.whole = r.out.Len()
		}
	default:
		r.write(1)
	}
}

// redirects reports whether the character here belongs to a redirection
// (isRedirection). The `&` of `\>&` does not: the `>` is text, and the command ends
// behind it.
func (r *lineReader) redirects() bool {
	escapes := 0
	for i := r.at - 2; i >= r.now.wordAt && r.runes[i] == '\\'; i-- {
		escapes++
	}
	return isRedirection(r.runes, r.at) && escapes%2 == 0
}

// word is the part of the current word that stands in front of here.
func (r *lineReader) word() []rune { return r.runes[r.now.wordAt:r.at] }

// namesArray reports whether the word in front of a `[` is one that bash may
// assign to.
func (r *lineReader) namesArray() bool {
	word := r.word()
	return (!r.now.words.plain || r.now.assigns) && len(word) <= longestName && bindingName(string(word))
}

// endWord takes note of the current word, which ends here.
func (r *lineReader) endWord() {
	word := r.word()
	if len(word) == 0 {
		return
	}
	head, end := word[:min(len(word), longestName)], word[max(0, len(word)-3):]
	name := strings.IndexAny(string(head), "=[+")
	r.now.assigns = (!r.now.words.plain || r.now.assigns) && name > 0 && bindingName(string(head)[:name])
	r.now.lists = r.now.lists || !r.now.words.plain && r.now.words.free == 0 && listWords[string(head)]
	r.now.words.end(word)
	r.now.last = string(end)
}

// openBracket reads a `(` that no expansion begins with.
func (r *lineReader) openBracket() {
	before := r.word()
	// In bash `!(` is a pattern where no command can stand. Behind `if` one can.
	pattern := r.shell == bashComments && len(before) > 0 && strings.ContainsRune("!?*+@", before[len(before)-1]) &&
		(r.now.kind == frameArray || r.now.lists)
	commands := r.now.words.bracket(before)
	closed := r.at + 1
	for closed < len(r.runes) && (r.runes[closed] == ' ' || r.runes[closed] == '\t') {
		closed++
	}
	switch {
	case len(before) == 1 && before[0] == '=': // a substitution of zsh
		r.push(readFrame{kind: frameCommands}, 1)
	case len(before) > 0 && before[len(before)-1] == '=':
		r.push(readFrame{kind: frameArray}, 1)
	case pattern, r.now.words.inTest && (len(before) > 0 || !groupsInTest[r.now.last]):
		r.push(readFrame{kind: frameGlob}, 1)
	case r.now.words.inTest:
		r.push(readFrame{kind: frameArray, words: clauseWords{inTest: true}}, 1)
	case closed < len(r.runes) && r.runes[closed] == ')': // the head of a function
		r.write(closed + 1 - r.at)
		r.beginCommand()
	case commands && r.peek(0, "(("):
		arithmetic, paired := r.arithmetic(r.at)
		if arithmetic {
			r.push(readFrame{kind: frameArithmetic}, 2)
			return
		}
		r.push(readFrame{kind: frameSubshell}, 1)
		if paired && !r.joins {
			r.out.WriteByte(' ') // to the ladder it is arithmetic all the same
		}
	case commands:
		r.push(readFrame{kind: frameSubshell}, 1)
	default:
		r.push(readFrame{kind: frameGlob}, 1)
	}
}

// listWords begin a command with a list of words or patterns in it.
var listWords = map[string]bool{"for": true, "foreach": true, "select": true, "case": true}

// groupsInTest are the words of `[[ … ]]` with a condition behind them, which a
// bracket can group, and "" is the beginning of one. Behind any other word stands
// an operand, in which a bracket holds nothing but text.
var groupsInTest = map[string]bool{"": true, "[[": true, "!": true}

// closeBracket reads a `)` in a list of commands. One that closes nothing ends
// a pattern of `case`.
func (r *lineReader) closeBracket() {
	r.endWord()
	kind, open := r.now.kind, len(r.open) > 0
	holds := open && (kind == frameCommands || kind == frameSubshell || kind == frameArray)
	if holds && kind != frameArray {
		r.fillEmpty()
	}
	r.closeAt(holds)
	endsWord := kind == frameArray && r.shell == zshComments
	if !holds || kind == frameSubshell || r.now.words.inTest || endsWord {
		r.beginCommand()
	}
}
