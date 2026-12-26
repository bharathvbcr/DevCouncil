package prgate

import (
	"cmp"
	"html"
	"regexp"
	"slices"
	"strings"
	"unicode/utf8"
)

// SanitizeReviewMarkdown makes model-written Markdown safe to post under our
// name. Outside code it breaks @mentions and issue references (by turning them
// into code), shows images as text, escapes raw HTML and removes HTML comments,
// so the text can neither notify anyone nor forge one of our hidden markers.
// Code keeps its content, except that "<!--" is broken up.
//
// The danger is disagreeing with GitHub about what is code: text we skip as
// code but GitHub renders is unfiltered. So anything ambiguous is treated as
// text, and what we do accept as code is written back in a form with only one
// reading:
//   - fences move to column 0, get blank lines around them, a length no line of
//     their content can close, and always a closing line;
//   - a code span must open and close on one line, and in text that may hold a
//     table it must not cross a cell; every other backtick is escaped.
//
// The function is idempotent.
func SanitizeReviewMarkdown(s string) string {
	return rewriteReviewMarkdown(s, sanitizeReviewText)
}

// uncoverReviewMarkdown does only the first half of SanitizeReviewMarkdown: it
// undoes what could hide a pattern, and neutralizes nothing.
func uncoverReviewMarkdown(s string) string {
	return rewriteReviewMarkdown(s, func(text string) string {
		text, _ = uncoverReviewText(text)
		return text
	})
}

// rewriteReviewMarkdown applies rewriteText to the text between fences and
// writes the fences back in their canonical form.
func rewriteReviewMarkdown(s string, rewriteText func(string) string) string {
	lines := strings.Split(normalizeReviewText(s), "\n")
	var blocks, text []string
	flush := func() {
		block := strings.Trim(rewriteText(strings.Join(text, "\n")), "\n")
		if strings.TrimSpace(block) != "" {
			blocks = append(blocks, block)
		}
		text = nil
	}
	for i := 0; i < len(lines); i++ {
		fence, ok := parseFenceOpen(lines[i])
		if !ok {
			text = append(text, lines[i])
			continue
		}
		flush()
		content, end := fence.content(lines[i+1:])
		closed := end < len(lines)-(i+1)
		i += end + 1
		code := strings.Join(content, "\n")
		if !closed {
			// Often text cut off mid-block. It stays code, but nobody chose
			// where it ends, so comments in it are dropped as in text.
			code = removeHTMLComments(code, false)
			if strings.TrimSpace(code) == "" {
				continue
			}
		}
		blocks = append(blocks, renderFence(fence.info, code, len(content) > 0))
	}
	flush()
	return strings.TrimSpace(strings.Join(blocks, "\n\n"))
}

// normalizeReviewText leaves only valid UTF-8 with \n line ends, and drops
// control characters and the bidirectional overrides that can make code read
// differently from what it is.
func normalizeReviewText(s string) string {
	s = strings.ToValidUTF8(s, "\uFFFD")
	s = strings.ReplaceAll(s, "\r\n", "\n")
	return strings.Map(func(r rune) rune {
		switch {
		case r == '\r':
			return '\n'
		case r == '\n' || r == '\t':
			return r
		case r < 0x20 || r == 0x7f,
			r >= 0x202a && r <= 0x202e, r >= 0x2066 && r <= 0x2069:
			return -1
		}
		return r
	}, s)
}

// Fences.

// A list bullet before the fence is matched so that it can be dropped: a fence
// inside a list item ends with the item, which is one of the readings to avoid.
var (
	fenceOpenRE = regexp.MustCompile("^[ \\t]*(?:(?:[-*+]|[0-9]{1,9}[.)])[ \\t]+)?(`{3,}|~{3,})(.*)$")
	backticksRE = regexp.MustCompile("`{3,}")
	fenceInfoRE = regexp.MustCompile(`^[A-Za-z0-9_+#.\-]{1,32}`)
)

type markdownFence struct {
	char   byte
	length int
	indent int
	info   string
}

func parseFenceOpen(line string) (markdownFence, bool) {
	m := fenceOpenRE.FindStringSubmatchIndex(line)
	if m == nil {
		return markdownFence{}, false
	}
	f := markdownFence{char: line[m[2]], length: m[3] - m[2], indent: m[2]}
	info := line[m[4]:m[5]]
	if f.char == '`' && strings.Contains(info, "`") {
		return markdownFence{}, false // a code span, not a fence
	}
	f.info = fenceInfoRE.FindString(strings.TrimSpace(info))
	// GitHub gives a suggestion block a button that commits its content.
	if strings.HasPrefix(strings.ToLower(f.info), "suggestion") {
		f.info = ""
	}
	return f, true
}

// content returns the fence's lines and the index of its closing line in rest,
// or len(rest) if it is never closed.
func (f markdownFence) content(rest []string) ([]string, int) {
	var out []string
	for i, line := range rest {
		trimmed := strings.Trim(line, " \t")
		if len(trimmed) >= f.length && strings.Trim(trimmed, string(f.char)) == "" {
			return out, i
		}
		cut := 0
		for cut < f.indent && cut < len(line) && (line[cut] == ' ' || line[cut] == '\t') {
			cut++
		}
		out = append(out, line[cut:])
	}
	return out, len(rest)
}

func renderFence(info, code string, hasLines bool) string {
	length := 3
	for _, run := range backticksRE.FindAllString(code, -1) {
		length = max(length, len(run)+1)
	}
	fence := strings.Repeat("`", length)
	if !hasLines {
		return fence + info + "\n" + fence
	}
	return fence + info + "\n" + breakCommentOpeners(code) + "\n" + fence
}

func breakCommentOpeners(code string) string {
	return strings.ReplaceAll(code, "<!--", "<! --")
}

// Text between fences.

// uncoverReviewText undoes everything that could hide a pattern: comments inside
// a word, characters written as entities, autolink brackets. It also reports
// whether the text may hold a table.
func uncoverReviewText(text string) (uncovered string, mayHoldTable bool) {
	text = removeHTMLComments(text, true)
	mayHoldTable = slices.ContainsFunc(strings.Split(text, "\n"), isTableDelimiterRow)
	text = decodeHiddenEntities(text, mayHoldTable)
	return unwrapAutolinks(text, mayHoldTable), mayHoldTable
}

// sanitizeReviewText uncovers the text, then neutralizes it line by line.
func sanitizeReviewText(text string) string {
	text, mayHoldTable := uncoverReviewText(text)
	lines := strings.Split(text, "\n")
	brackets := 0
	for i, line := range lines {
		lines[i], brackets = neutralizeLine(line, brackets, mayHoldTable)
	}
	return strings.Join(lines, "\n")
}

var tableDelimiterRE = regexp.MustCompile(`^[ \t>]*(?:(?:[-*+]|[0-9]{1,9}[.)])[ \t]+)*[|:\- \t]*-[|:\- \t]*$`)

// isTableDelimiterRow is deliberately loose. A thematic break matches too, which
// only costs a code span holding a pipe its formatting.
func isTableDelimiterRow(line string) bool {
	return tableDelimiterRE.MatchString(line) ||
		strings.Contains(line, "&") && tableDelimiterRE.MatchString(html.UnescapeString(line))
}

// spanScanner finds code spans that open and close on one line. Offsets passed
// to end must not go backwards.
type spanScanner struct {
	text         string
	mayHoldTable bool
	lineEnd      int
	lastRun      map[int]int // backtick run length -> offset of its last run on this line
}

// end returns the length of the backtick run at i and, if that run opens a code
// span, the offset just past the span.
func (s *spanScanner) end(i int) (run, end int, ok bool) {
	run = byteRun(s.text, i, '`')
	if s.lastRun == nil || i >= s.lineEnd {
		// Knowing the last run of each length keeps this linear on hostile input.
		s.lineEnd = len(s.text)
		if nl := strings.IndexByte(s.text[i:], '\n'); nl >= 0 {
			s.lineEnd = i + nl
		}
		s.lastRun = map[int]int{}
		for j := i; j < s.lineEnd; {
			if n := byteRun(s.text, j, '`'); n > 0 {
				s.lastRun[n] = j
				j += n
			} else {
				j++
			}
		}
	}
	if s.lastRun[run] <= i {
		return run, 0, false
	}
	for j := i + run; j < s.lineEnd; {
		n := byteRun(s.text, j, '`')
		if n == run {
			if s.mayHoldTable && hasUnescapedPipe(s.text[i+run:j]) {
				return run, 0, false
			}
			return run, j + run, true
		}
		j += max(n, 1)
	}
	return run, 0, false
}

func byteRun(s string, i int, c byte) int {
	n := 0
	for i+n < len(s) && s[i+n] == c {
		n++
	}
	return n
}

func hasUnescapedPipe(s string) bool {
	for i := 0; i < len(s); i++ {
		switch s[i] {
		case '\\':
			i++
		case '|':
			return true
		}
	}
	return false
}

// skipVerbatim returns the offset past an escaped character or a code span at i,
// or i if there is neither. A backtick run that opens nothing is skipped whole.
func skipVerbatim(text string, i int, spans *spanScanner) int {
	switch {
	case isEscapePair(text, i):
		return i + 2
	case text[i] == '`':
		run, end, ok := spans.end(i)
		if ok {
			return end
		}
		return i + run
	}
	return i
}

func isEscapePair(s string, i int) bool {
	return s[i] == '\\' && i+1 < len(s) && isASCIIPunct(s[i+1])
}

func isASCIIPunct(c byte) bool {
	return c > 0x20 && c < 0x7f && !isASCIIAlnum(c)
}

func isASCIIAlnum(c byte) bool {
	return c >= '0' && c <= '9' || isASCIILetter(c)
}

func isASCIILetter(c byte) bool {
	return c >= 'a' && c <= 'z' || c >= 'A' && c <= 'Z'
}

// removeHTMLComments deletes complete comments. A comment that is never closed
// would hide the rest of the text, so only its opener is broken up: by the last
// step in text, here in code.
func removeHTMLComments(text string, isText bool) string {
	if !strings.Contains(text, "<!--") {
		return text
	}
	var b strings.Builder
	spans := spanScanner{text: text}
	closable := true
	for i := 0; i < len(text); {
		if isText {
			if next := skipVerbatim(text, i, &spans); next > i {
				b.WriteString(text[i:next])
				i = next
				continue
			}
		}
		if closable && strings.HasPrefix(text[i:], "<!--") {
			body := text[i+4:]
			switch end := strings.Index(body, "-->"); {
			case strings.HasPrefix(body, ">"):
				i += 5
				continue
			case strings.HasPrefix(body, "->"):
				i += 6
				continue
			case end >= 0:
				i += 4 + end + 3
				continue
			default:
				closable = false
			}
		}
		b.WriteByte(text[i])
		i++
	}
	if !isText {
		return breakCommentOpeners(b.String())
	}
	return b.String()
}

var (
	entityRE = regexp.MustCompile(`^&(?:#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[A-Za-z][A-Za-z0-9]{0,31});`)
	// entityJoinRE is an ampersand that is plain text now but could start an
	// entity once the one right after it is decoded.
	entityJoinRE = regexp.MustCompile(`^&#?[0-9A-Za-z]{0,40}&`)
)

func entityAt(s string, i int) string {
	return entityRE.FindString(s[i:min(len(s), i+40)])
}

// hiddenEntity returns the character decodeHiddenEntities writes for entity, or
// "" if it leaves the entity alone.
func hiddenEntity(entity string) string {
	if c := html.UnescapeString(entity); len(c) == 1 && (isASCIIAlnum(c[0]) || strings.Contains("@#/-", c)) {
		return c
	}
	return ""
}

// decodeHiddenEntities writes out letters, digits and the few symbols a mention
// or a reference is made of when they are spelled as entities: GitHub looks for
// mentions after decoding, so "&#64;name" notifies like "@name".
func decodeHiddenEntities(text string, mayHoldTable bool) string {
	if !strings.Contains(text, "&") {
		return text
	}
	var b strings.Builder
	spans := spanScanner{text: text, mayHoldTable: mayHoldTable}
	for i := 0; i < len(text); {
		if next := skipVerbatim(text, i, &spans); next > i {
			b.WriteString(text[i:next])
			i = next
			continue
		}
		if text[i] != '&' {
			b.WriteByte(text[i])
			i++
			continue
		}
		if entity := entityAt(text, i); entity != "" {
			b.WriteString(cmp.Or(hiddenEntity(entity), entity))
			i += len(entity)
			continue
		}
		b.WriteByte('&')
		if join := entityJoinRE.FindString(text[i:min(len(text), i+44)]); join != "" &&
			hiddenEntity(entityAt(text, i+len(join)-1)) != "" {
			b.WriteString("amp;")
		}
		i++
	}
	return b.String()
}

var autolinkRE = regexp.MustCompile(`^<((?:(?i:https?|ftp)://|(?i:mailto):)[A-Za-z0-9._~:/?#@!$&'()*+,;=%\[\]\-]+|[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+)>`)

// unwrapAutolinks turns <https://example.com> into a bare link, which GitHub
// also links, so that every remaining "<" can be escaped.
func unwrapAutolinks(text string, mayHoldTable bool) string {
	if !strings.Contains(text, "<") {
		return text
	}
	var b strings.Builder
	spans := spanScanner{text: text, mayHoldTable: mayHoldTable}
	for i := 0; i < len(text); {
		if next := skipVerbatim(text, i, &spans); next > i {
			b.WriteString(text[i:next])
			i = next
			continue
		}
		if text[i] == '<' {
			if m := autolinkRE.FindStringSubmatch(text[i:]); m != nil {
				if i > 0 && isASCIIAlnum(text[i-1]) {
					b.WriteByte(' ')
				}
				b.WriteString(m[1])
				i += len(m[0])
				// Without the brackets the link runs to the next space.
				if i < len(text) && text[i] != ' ' && text[i] != '\t' && text[i] != '\n' {
					b.WriteByte(' ')
				}
				continue
			}
		}
		b.WriteByte(text[i])
		i++
	}
	return b.String()
}

var (
	bareURLRE = regexp.MustCompile(`^(?:(?i:https?|ftp)://|(?i:www)\.)[A-Za-z0-9]`)
	// linkedURLRE is a URL GitHub is sure to link, and so not search for
	// references.
	linkedURLRE   = regexp.MustCompile(`^(?:(?i:https?|ftp)://|(?i:www)\.)[A-Za-z0-9\-]+(?:\.[A-Za-z0-9\-]+)*(?::[0-9]+)?[/?#]`)
	mentionRE     = regexp.MustCompile(`^@[A-Za-z0-9][A-Za-z0-9\-]*(?:/[A-Za-z0-9_\-]+)?`)
	issueNumberRE = regexp.MustCompile(`^#[0-9]+`)
	ghIssueRE     = regexp.MustCompile(`^(?i:gh)-[0-9]+`)
)

// lineNeutralizer rewrites one line outside fences. It decides on what has
// already been written, never on the original text, so a second run sees what
// the first one saw.
type lineNeutralizer struct {
	in      string
	out     []byte
	spanEnd int // len(out) just after a code span, else unrelated

	// brackets counts the "[" still open, earlier lines included. GitHub does
	// not turn a URL into a link after one.
	brackets int
}

// neutralizeLine takes the number of "[" left open by the lines above and
// returns the number open after this one.
func neutralizeLine(line string, brackets int, mayHoldTable bool) (string, int) {
	if strings.TrimSpace(line) == "" {
		return line, 0
	}
	n := lineNeutralizer{in: line, spanEnd: -1, brackets: brackets}
	spans := spanScanner{text: line, mayHoldTable: mayHoldTable}
	for i := 0; i < len(line); {
		i = n.step(i, &spans)
	}
	return string(n.out), n.brackets
}

// step consumes something at i and returns the offset after it.
func (n *lineNeutralizer) step(i int, spans *spanScanner) int {
	rest := n.in[i:]
	switch c := rest[0]; {
	case isEscapePair(n.in, i):
		// Escaping hides none of these from GitHub's mention and reference
		// search, which reads the rendered text. Drop the backslash and look at
		// the character itself.
		next := rest[1]
		if next == '@' || next == '<' || next == '#' && issueNumberRE.MatchString(rest[1:]) {
			return i + 1
		}
		n.write(rest[:2])
		return i + 2

	case c == '`':
		run, end, ok := spans.end(i)
		if !ok {
			n.write(strings.Repeat("\\`", run))
			return i + run
		}
		if n.spanEnd == len(n.out) {
			n.write(" ") // two spans would merge their backticks
		}
		n.write(breakCommentOpeners(n.in[i:end]))
		n.spanEnd = len(n.out)
		return end

	case c == '~':
		run := byteRun(n.in, i, '~')
		if run >= 3 {
			n.write(strings.Repeat(`\~`, run)) // could open a fence
		} else {
			n.write(rest[:run])
		}
		return i + run

	case c == '<':
		n.write("&lt;")
		return i + 1

	case strings.HasPrefix(rest, "!["):
		n.write(`!\[`)
		return i + 2

	case c == '&':
		entity := entityAt(n.in, i)
		n.write(entity)
		if entity == "" {
			n.write("&")
			return i + 1
		}
		return i + len(entity)

	case c == '@':
		if name := mentionRE.FindString(rest); name != "" && !n.endsLikeEmailUser() {
			n.writeCode(name)
			return i + len(name)
		}

	case c == '#':
		if startsReference(issueNumberRE, rest) {
			ref := issueNumberRE.FindString(rest)
			n.writeCode(n.takeRepositoryName() + ref)
			return i + len(ref)
		}

	case !isASCIILetter(n.last()):
		if bareURLRE.MatchString(rest) {
			return i + n.writeURL(rest)
		}
		if startsReference(ghIssueRE, rest) && !isASCIIAlnum(n.last()) {
			ref := ghIssueRE.FindString(rest)
			n.writeCode(ref)
			return i + len(ref)
		}
	}
	n.countBracket(rest[0])
	_, size := utf8.DecodeRuneInString(rest)
	n.write(rest[:size])
	return i + size
}

func (n *lineNeutralizer) write(s string) { n.out = append(n.out, s...) }

func (n *lineNeutralizer) last() byte {
	if len(n.out) == 0 {
		return '\n'
	}
	return n.out[len(n.out)-1]
}

// writeCode writes text as a code span, clear of any backtick or backslash
// before it that would change what the opening backtick means.
func (n *lineNeutralizer) writeCode(text string) {
	if last := n.last(); last == '`' || last == '\\' {
		n.write(" ")
	}
	n.write("`" + text + "`")
	n.spanEnd = len(n.out)
}

// endsLikeEmailUser reports whether an "@" here would sit inside an address,
// where GitHub does not see a mention. "a@b@c" is not an address.
func (n *lineNeutralizer) endsLikeEmailUser() bool {
	if !isASCIIAlnum(n.last()) {
		return false
	}
	i := len(n.out)
	for i > 0 && (isASCIIAlnum(n.out[i-1]) || strings.IndexByte("._+-", n.out[i-1]) >= 0) {
		i--
	}
	return i == 0 || n.out[i-1] != '@'
}

// takeRepositoryName removes and returns the "owner/repo" already written just
// before an issue number, so the reference is neutralized whole.
func (n *lineNeutralizer) takeRepositoryName() string {
	i := len(n.out)
	for i > 0 && i != n.spanEnd && (isASCIIAlnum(n.out[i-1]) || strings.IndexByte("._/-", n.out[i-1]) >= 0) {
		i--
	}
	for i < len(n.out) && !isASCIIAlnum(n.out[i]) {
		i++
	}
	name := string(n.out[i:])
	n.out = n.out[:i]
	return name
}

// startsReference reports whether s starts with a reference that also ends. A
// letter after the number continues the word, unless it is the first of a link.
func startsReference(ref *regexp.Regexp, s string) bool {
	end := len(ref.FindString(s))
	return end > 0 && (end == len(s) || !isASCIIAlnum(s[end]) || bareURLRE.MatchString(s[end:]))
}

// writeURL copies the bare URL at the start of rest and returns its length. It
// stays a working link: only an "@" that could be a mention is changed, to its
// percent-encoding, which means the same in a URL. Where the URL stops short of
// a space, one is added so every parser stops there too.
func (n *lineNeutralizer) writeURL(rest string) int {
	linked := linkedURLRE.MatchString(rest) && n.brackets == 0
	if rest[0] == 'w' || rest[0] == 'W' {
		// A link with no scheme needs one of these before it.
		linked = linked && strings.IndexByte("\n \t(*_~", n.last()) >= 0
	}
	for i := 0; i < len(rest); i++ {
		afterWord := isASCIIAlnum(n.last())
		linked = linked && rest[i] != '|' // could end a table cell, and the link
		switch c := rest[i]; {
		case c == ' ' || c == '\t':
			return i
		case c == '<' || c == '`' || strings.HasPrefix(rest[i:], "\\`") || strings.HasPrefix(rest[i:], "!["):
			n.write(" ")
			return i
		case c == '#' && !(linked && (afterWord || n.last() == '/')) && startsReference(issueNumberRE, rest[i:]),
			!linked && !afterWord && startsReference(ghIssueRE, rest[i:]):
			n.write(" ")
			return i
		case strings.HasPrefix(rest[i:], `\\`), strings.HasPrefix(rest[i:], `\&`):
			// Together, or the second character would be read as starting an
			// escape or an entity.
			n.write(rest[i : i+2])
			i++
		case c == '&' && entityAt(rest, i) != "":
			entity := entityAt(rest, i)
			n.write(entity)
			i += len(entity) - 1
		case c == '@' && !afterWord:
			n.write("%40")
		default:
			if !linked {
				n.countBracket(c)
			}
			n.out = append(n.out, c)
		}
	}
	return len(rest)
}

func (n *lineNeutralizer) countBracket(c byte) {
	switch c {
	case '[':
		n.brackets++
	case ']':
		n.brackets = max(n.brackets-1, 0)
	}
}
