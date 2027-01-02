package policy

import (
	"cmp"
	"errors"
	"fmt"
	"iter"
	"regexp"
	"slices"
	"strings"
	"sync"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"

	"mvdan.cc/sh/v3/syntax"
)

// A second reading of the line, by a shell parser. The scanners of this package
// find a command by its place in the text, so a form they misread hides one. The
// parser misreads other forms (its heredocs, and quotes inside `${…}`), so neither
// stands in for the other.
//
// What the parser finds only adds refusals. It never takes the place of one the
// scanners gave, except by a hard one for what the line does.

// parsedDialects are the shells a line may be given to. The scanners do not know
// which, so a command that any of them runs counts.
var parsedDialects = []syntax.LangVariant{syntax.LangBash, syntax.LangZsh, syntax.LangPOSIX}

// parsedLine is a line as the parser reads it.
type parsedLine struct {
	// commands are the simple commands in it, those in substitutions and in the
	// bodies of compound commands included.
	commands []parsedText
	// unread is why the line counts as one that cannot be read. For a line without a
	// substitution bash or zsh is enough, because each has everyday forms the other
	// rejects (`ls **/*.ts(.N)`). With one, bash has to read it: the parser takes
	// some of zsh's own forms for text, as in `${x:s/'$(cmd)'/b/}`.
	unread error
}

// parsedText is a command as a reading of its own for the rules of this package. No
// other command stands in it, so that how one is read cannot hide the next.
type parsedText struct {
	// text is the command behind the assignments it refers to, one to a line.
	text string
	// command is the command alone.
	command string
	// doubtful is a command that runs only if the string it stands in is used as a
	// number (subscriptSubstitutionStart).
	doubtful bool
}

// maxParsedText bounds the text made of a line, whose commands may each refer to
// all of its assignments.
const maxParsedText = 1 << 20

func parseLine(line string, limit *LineTime) parsedLine {
	var p parsedLine
	// The dialects share what they find. A value that one of them does not see set
	// (sh knows no `declare`) would make a command of its own with an unknown name.
	var commands []parsedCommand
	errs, zsh, tried := map[syntax.LangVariant]error{}, parsedAs{}, false
	for _, dialect := range parsedDialects {
		read, err := parseLineAs(line, dialect, 0, limit)
		if err != nil && !tried {
			tried = true
			if spaced := spacedSubshells(line); spaced != line {
				line = spaced
				read, err = parseLineAs(line, dialect, 0, limit)
			}
		}
		commands, errs[dialect] = append(commands, read.commands...), err
		if dialect == syntax.LangZsh {
			zsh = read
		}
	}
	seen, size := map[parsedText]bool{}, 0
	for t := range withValues(commands) {
		// Counted before it is known to be new, because it was made.
		if size += len(t.text); size > maxParsedText {
			p.unread = errTooManyValues
			return p
		}
		if limit.Up(slowCommands) {
			return p // refused for the time by whoever asked
		}
		if !seen[t] {
			seen[t] = true
			p.commands = append(p.commands, t)
		}
	}
	// POSIX sh does not count: it rejects many ordinary lines.
	if bash := errs[syntax.LangBash]; bash != nil && !onlyFraming(line) &&
		(errs[syntax.LangZsh] != nil || mayRunWithin(line) && !zsh.readsAll(line)) {
		p.unread = bash
	}
	return p
}

var errTooManyValues = errors.New("its commands refer to more values than the gate reads")

// spacedSubshells returns line with a blank between the brackets of each `((` that
// begins two subshells and no arithmetic, as in `((a; b) | c)`. The shells tell them
// apart by how they end, and the parser does not. It looks at no more than
// maxParsedText in all, since brackets nest.
func spacedSubshells(line string) string {
	if !strings.Contains(line, "((") {
		return line
	}
	runes := []rune(line)
	var b strings.Builder
	quote, looked := rune(0), 0
	for i := 0; i < len(runes); {
		if next, now, handled := shellQuoteStep(runes, i, quote); handled {
			b.WriteString(string(runes[i:next]))
			quote, i = now, next
			continue
		}
		b.WriteRune(runes[i])
		begins := runes[i] == '(' && i+1 < len(runes) && runes[i+1] == '(' && (quote == 0 || i > 0 && runes[i-1] == '$')
		if begins && looked < maxParsedText {
			span, err := matchParens(runes, i, true)
			switch {
			case err != nil:
				looked += len(runes) - i
			default:
				looked += span.close - i
				if !span.paired {
					b.WriteByte(' ')
				}
			}
		}
		i++
	}
	return b.String()
}

// readsAll reports whether every opening of a substitution in line is one that this
// reading took for that, and so looked into.
func (p parsedAs) readsAll(line string) bool {
	if strings.Contains(line, "\\\n") || strings.Contains(line, "\\`") {
		return false // where they stand is not where the parser says
	}
	for _, at := range openingsRe().FindAllStringIndex(line, -1) {
		if !p.openings[at[0]] {
			return false
		}
	}
	return true
}

var openingsRe = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile("[$<>=]\\(|`|\\$\\{[|\\s]") })

// mayRunWithin reports whether line has what begins a substitution, quoted or not.
func mayRunWithin(line string) bool {
	return opensSubstitutionRe().MatchString(strings.ReplaceAll(line, "\\\n", ""))
}

// opensSubstitutionRe leaves out the `=(` of an array.
var opensSubstitutionRe = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile("[$<>]\\(|`|\\$\\{[| ]|(?:^|[^A-Za-z0-9_\\]+])=\\(") })

// onlyFraming reports whether line is nothing but pieces of compound commands, such
// as `done` or `for x in a; do`. No shell reads it to its end, and it runs nothing.
func onlyFraming(line string) bool {
	return !slices.ContainsFunc(SplitCommandChain(line), func(part string) bool {
		return !isBoundedShellCompoundFraming(collapseSpaces(part))
	})
}

// withValues returns the commands behind the assignments they refer to.
func withValues(commands []parsedCommand) iter.Seq[parsedText] {
	return func(yield func(parsedText) bool) {
		// The rules judge a set of values and no order, so each counts once.
		sets, once := map[string][]int{}, map[parsedCommand]bool{}
		for i, c := range commands {
			if c.sets != "" && !once[c] {
				once[c] = true
				sets[c.sets] = append(sets[c.sets], i)
			}
		}
		for _, c := range commands {
			if c.sets != "" || once[c] {
				continue
			}
			once[c] = true
			var values []int
			named := map[string]bool{}
			// A value may refer to another name.
			for names := namesIn(c.text); len(names) > 0; {
				name := names[len(names)-1]
				names = names[:len(names)-1]
				if named[name] {
					continue
				}
				named[name] = true
				for _, i := range sets[name] {
					values = append(values, i)
					names = append(names, namesIn(commands[i].text)...)
				}
			}
			for values := range judgeableValues(commands, values) {
				slices.Sort(values)
				var all, plain strings.Builder
				for _, i := range values {
					all.WriteString(commands[i].text + "\n")
					if !commands[i].apart {
						plain.WriteString(commands[i].text + "\n")
					}
				}
				if !yield(parsedText{all.String() + c.text, c.text, c.doubtful}) {
					return
				}
				// A value that the scanners may misread hides no other.
				if plain.Len() < all.Len() && !yield(parsedText{plain.String() + c.text, c.text, c.doubtful}) {
					return
				}
			}
		}
	}
}

// judgeableValues yields the assignments a command refers to, all at once when the
// rules judge that many combinations. When not, it yields some values of one name at a
// time, with the names that have only one: the branches of a `case` set names together,
// and a line is not refused for combinations that never occur.
func judgeableValues(commands []parsedCommand, values []int) iter.Seq[[]int] {
	return func(yield func([]int) bool) {
		byName, names := map[string][]int{}, []string{}
		for _, i := range values {
			name := commands[i].sets
			if byName[name] == nil {
				names = append(names, name)
			}
			byName[name] = append(byName[name], i)
		}
		// The rules know a few values of their own, and take a name for unknown too.
		const atOnce = maxBindingValues / 2
		combinations := 1
		var single []int
		for _, name := range names {
			combinations = min(combinations*(len(byName[name])+1), maxBindingVariants+1)
			if len(byName[name]) == 1 {
				single = append(single, byName[name]...)
			}
		}
		if combinations <= maxBindingVariants || len(single) == len(values) {
			yield(slices.Clone(values))
			return
		}
		for _, name := range names {
			if len(byName[name]) == 1 {
				continue
			}
			for some := range slices.Chunk(byName[name], atOnce) {
				if !yield(slices.Concat(single, some)) {
					return
				}
			}
		}
	}
}

var parameterNameRe = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(`\$\{?[#!]?([A-Za-z_][A-Za-z0-9_]*)`) })

func namesIn(text string) (names []string) {
	for _, m := range parameterNameRe().FindAllStringSubmatch(text, -1) {
		names = append(names, m[1])
	}
	return names
}

// withoutSubstitutions returns clause with nothing in its substitutions, as
// commandRenderer writes them.
func withoutSubstitutions(clause string) string {
	runes := []rune(clause)
	var b strings.Builder
	quote := rune(0)
	for i := 0; i < len(runes); {
		next, now, handled := shellQuoteStep(runes, i, quote)
		if !handled {
			next, now = i+1, quote
			var err error
			empty := ""
			switch {
			case runes[i] == '`':
				_, next, err = scanBacktickSpan(runes, i)
				empty = "$(:)"
			case strings.HasPrefix(string(runes[i:min(i+3, len(runes))]), "$(("):
				return clause // the scanners and the parser differ on these
			case i+1 < len(runes) && runes[i+1] == '(' && (runes[i] == '$' || quote == 0 && (runes[i] == '<' || runes[i] == '>')):
				_, next, err = scanParenSpan(runes, i+1)
				empty = string(runes[i]) + "(:)"
			}
			if err != nil {
				return clause
			}
			if empty != "" {
				b.WriteString(empty)
				i = next
				continue
			}
		}
		b.WriteString(string(runes[i:next]))
		quote, i = now, next
	}
	return b.String()
}

// clauseKey is a command with its blanks outside quotes made one, the blanks behind
// a redirection's operator removed, and without the reserved words in front that
// the rules peel off.
func clauseKey(command string) string {
	runes := []rune(strings.TrimSpace(command))
	var b strings.Builder
	quote, blank, operator := rune(0), false, false
	for i := 0; i < len(runes); {
		next, now, handled := shellQuoteStep(runes, i, quote)
		if !handled {
			next, now = i+1, quote
			if quote == 0 && (runes[i] == ' ' || runes[i] == '\t') {
				blank, i = !operator, next
				continue
			}
		}
		if blank {
			b.WriteByte(' ')
		}
		b.WriteString(string(runes[i:next]))
		operator = !handled && quote == 0 && (runes[i] == '<' || runes[i] == '>')
		blank, quote, i = false, now, next
	}
	key := b.String()
	for {
		word, rest, more := strings.Cut(key, " ")
		if !more || !shellReservedPrefixes[word] {
			return key
		}
		key = rest
	}
}

// parseLineAs returns the simple commands of line in one dialect, and with an error
// those in front of it: a shell runs a line of a script before it reads the next. The
// parser is not written for hostile input, so a panic in it is a line it cannot read.
func parseLineAs(line string, dialect syntax.LangVariant, depth int, limit *LineTime) (read parsedAs, err error) {
	if depth > maxSubstitutionDepth || limit.Up(slowCommands) {
		return parsedAs{}, errNestedTooDeep
	}
	r := commandRenderer{line: line}
	openings := map[int]bool{}
	defer func() {
		if failed := recover(); failed != nil {
			err = fmt.Errorf("the parser failed: %v", failed)
		}
		read = parsedAs{r.commands, openings}
	}()
	var statements []*syntax.Stmt
	for statement, e := range syntax.NewParser(syntax.Variant(dialect)).StmtsSeq(strings.NewReader(line)) {
		if e != nil {
			err = e
			break
		}
		statements = append(statements, statement)
	}
	asked := map[*syntax.SglQuoted]bool{}
	// begins takes note of where a substitution, or what looks like one, begins.
	begins := func(at syntax.Pos) { openings[int(at.Offset())] = true }
	// quoted looks at an expression, where quotes do not keep a substitution from
	// running. One whose opening is itself escaped is not read.
	quoted := func(node syntax.Node, within func(string, bool)) {
		escaped := quotedInArithmetic(node, asked, within)
		if escaped {
			err = cmp.Or(err, errors.New("an escaped substitution in an expression"))
		}
	}
	// within adds the commands of the substitutions in text, which the shells expand
	// and the parser takes for text.
	within := func(text string, doubtful bool) {
		spans, e := liveSubstitutions(text)
		if !doubtful {
			err = cmp.Or(err, e)
		}
		for _, span := range spans {
			more, e := parseLineAs(span, dialect, depth+1, limit)
			if !doubtful {
				err = cmp.Or(err, e)
			}
			for _, c := range more.commands {
				c.doubtful = c.doubtful || doubtful
				r.commands = append(r.commands, c)
			}
		}
	}
	r.functions = map[string]bool{}
	for _, statement := range statements {
		syntax.Walk(statement, func(node syntax.Node) bool {
			switch node := node.(type) {
			case *syntax.FuncDecl:
				for _, name := range append([]*syntax.Lit{node.Name}, node.Names...) {
					if name != nil {
						r.functions[name.Value] = true
					}
				}
			case *syntax.CmdSubst:
				begins(node.Left)
				if node.Backquotes {
					begins(node.Right)
				}
			case *syntax.ProcSubst:
				begins(node.OpPos)
			case *syntax.ArithmExp:
				begins(node.Left)
			case *syntax.ArrayExpr:
				openings[int(node.Lparen.Offset())-1] = true
			}
			return true
		})
	}
	for _, statement := range statements {
		if limit.Up(slowCommands) {
			break
		}
		syntax.Walk(statement, func(node syntax.Node) bool {
			switch node := node.(type) {
			case *syntax.ArithmExp, *syntax.ArithmCmd, *syntax.LetClause, *syntax.CStyleLoop:
				quoted(node, within)
			case *syntax.ParamExp:
				arithmetic := append([]syntax.ArithmExpr{node.Index}, node.Subscripts...)
				if node.Slice != nil {
					arithmetic = append(arithmetic, node.Slice.Offset, node.Slice.Length)
				}
				for _, expression := range arithmetic {
					if expression != nil {
						quoted(expression, within)
					}
				}
				for _, text := range append([]*syntax.Lit{node.Flags}, node.Modifiers...) {
					if text != nil {
						within(quotesRe().ReplaceAllString(text.Value, ""), false)
					}
				}
			case *syntax.Assign:
				if node.Index != nil {
					quoted(node.Index, within)
				}
			case *syntax.ArrayElem:
				if node.Index != nil {
					quoted(node.Index, within)
				}
			case *syntax.DblQuoted:
				// Nor do single quotes in `"${x:-'$(cmd)'}"`.
				for _, part := range node.Parts {
					if p, ok := part.(*syntax.ParamExp); ok && p.Exp != nil && p.Exp.Word != nil {
						quotedInArithmetic(p.Exp.Word, asked, within)
					}
				}
			case *syntax.SglQuoted:
				if at := subscriptSubstitutionStart(node.Value); at >= 0 {
					within(node.Value[at:], true)
				}
			case *syntax.Lit:
				if text := quotesRe().ReplaceAllString(node.Value, ""); text != node.Value {
					if at := subscriptSubstitutionStart(text); at >= 0 {
						within(text[at:], true)
					}
				}
			case *syntax.Stmt:
				r.statement(node)
			case *syntax.WordIter:
				r.loopValues(node)
			}
			return true
		})
	}
	return read, err
}

// parsedAs is a line in one dialect: its commands, and where substitutions, arithmetic
// and arrays begin in it.
type parsedAs struct {
	commands []parsedCommand
	openings map[int]bool
}

var quotesRe = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(`['"\\]`) })

// subscriptSubstitutionStart returns the start offset of the first array
// reference (`ident[...]`) whose balanced bracket subscript contains `$(` or
// backtick at any nesting depth, or -1 if none is present. In a string it is
// text until the string is used as a number, as `[[ 'a[$(cmd)]' -eq 1 ]]`,
// `read`, `let`, `declare -i`, and `printf -v` do. Unclosed brackets fail
// closed by matching any substitution seen while bracket depth is > 0.
func subscriptSubstitutionStart(text string) int {
	if strings.IndexByte(text, '[') < 0 || (!strings.Contains(text, "$(") && strings.IndexByte(text, '`') < 0) {
		return -1
	}
	for i := 0; i < len(text); {
		if !isSubscriptIdentStart(text[i]) {
			i++
			continue
		}
		start := i
		j := i + 1
		for j < len(text) && isSubscriptIdentPart(text[j]) {
			j++
		}
		if j >= len(text) || text[j] != '[' {
			i = j + 1
			continue
		}
		depth := 1
		k := j + 1
		for k < len(text) && depth > 0 {
			switch text[k] {
			case '[':
				depth++
			case ']':
				depth--
			case '`':
				return start
			case '$':
				if k+1 < len(text) && text[k+1] == '(' {
					return start
				}
			}
			k++
		}
		i = k
	}
	return -1
}

func isSubscriptIdentStart(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || b == '_'
}

func isSubscriptIdentPart(b byte) bool {
	return isSubscriptIdentStart(b) || (b >= '0' && b <= '9')
}

// quotedInArithmetic calls within with the texts between single quotes in an
// arithmetic expression, where they are no quotes. escaped is whether it holds a
// substitution that is written with a backslash, which some shells undo there. asked
// holds the texts that had their turn, since expressions nest.
func quotedInArithmetic(expression syntax.Node, asked map[*syntax.SglQuoted]bool, within func(text string, doubtful bool)) (escaped bool) {
	syntax.Walk(expression, func(node syntax.Node) bool {
		switch node := node.(type) {
		case *syntax.CmdSubst, *syntax.ProcSubst:
			return false // quotes in a command are quotes
		case *syntax.ArithmExp:
			return node == expression // one within is asked for itself
		case *syntax.SglQuoted:
			escaped = escaped || node.Dollar && strings.Contains(node.Value, "\\")
			if !asked[node] {
				asked[node] = true
				within(node.Value, false)
			}
		case *syntax.DblQuoted:
			for _, part := range node.Parts {
				if text, ok := part.(*syntax.Lit); ok {
					escaped = escaped || escapedOpening(text.Value)
				}
			}
			return false // one within has its own turn
		case *syntax.Lit:
			escaped = escaped || escapedOpening(node.Value)
		}
		return true
	})
	return escaped
}

func escapedOpening(text string) bool {
	return strings.Contains(text, "\\$(") || strings.Contains(text, "\\`")
}

// commandRenderer writes the simple commands of a parsed line back as text that
// the scanners and the parser read alike.
type commandRenderer struct {
	line     string
	commands []parsedCommand
	raw      bool // the command being written is apart
	// functions are the names of those the line defines.
	functions map[string]bool
}

// source is a node as it stands in the line, or "".
func (r *commandRenderer) source(node syntax.Node) string {
	from, to := node.Pos().Offset(), node.End().Offset()
	if from >= to || to > uint(len(r.line)) {
		return ""
	}
	return r.line[from:to]
}

type parsedCommand struct {
	text string
	// sets is the name an assignment sets, or "" for a command.
	sets string
	// apart is an assignment with a word that the parser does not take to pieces and
	// that holds quotes, blanks or operators, such as `*(e:'cmd':)`.
	apart bool
	// doubtful is parsedText's.
	doubtful bool
}

func (r *commandRenderer) statement(stmt *syntax.Stmt) {
	r.raw = false
	var words []string
	switch cmd := stmt.Cmd.(type) {
	case *syntax.CallExpr:
		if len(cmd.Args) == 0 || r.runsHere(cmd.Args[0]) {
			r.sets(cmd.Assigns)
		}
		if len(cmd.Args) > 0 {
			words = r.assignments(cmd.Assigns)
		}
		for _, arg := range cmd.Args {
			words = append(words, r.word(arg))
		}
	case *syntax.DeclClause:
		r.sets(cmd.Assigns)
		r.sets(cmd.Args)
		words = append(r.assignments(cmd.Assigns), cmd.Variant.Value)
		words = append(words, r.assignments(cmd.Args)...)
	}
	if len(words) > 1 && words[0] == "coproc" {
		words = words[1:] // no reserved word for the parser in zsh and sh
	}
	called := len(words) > 0
	for _, redirect := range stmt.Redirs {
		if redirect.Hdoc != nil || redirect.Op == syntax.Hdoc || redirect.Op == syntax.DashHdoc {
			continue // its body is input; the substitutions in it are walked
		}
		if !called {
			// The redirection of a compound command, or one without a command.
			words, called = append(words, ":"), true
		}
		descriptor := ""
		if redirect.N != nil {
			descriptor = redirect.N.Value
		}
		target := r.word(redirect.Word)
		if strings.HasPrefix(target, "<") || strings.HasPrefix(target, ">") {
			target = " " + target // `< <(cmd)` is no heredoc
		}
		words = append(words, descriptor+redirect.Op.String()+target)
	}
	r.add(words, "")
}

// runsHere reports whether the commands of the line may run within a command, so that
// the assignments in front of it reach them: it may be a function, or no plain name.
func (r *commandRenderer) runsHere(command *syntax.Word) bool {
	name := command.Lit()
	return name == "" || strings.Contains(name, "\\") || r.functions[name] || slices.Contains(evaluators, name)
}

// evaluators run a text in the shell itself, or keep what is set in front of them.
var evaluators = []string{"eval", ".", "source", "command", "builtin", "exec", "trap", "export", "readonly", "set", ":", "noglob", "nocorrect", "coproc"}

// sets writes assignments as values other commands may refer to.
func (r *commandRenderer) sets(assigns []*syntax.Assign) {
	for _, assign := range assigns {
		r.raw = false
		if assign.Name != nil && !assign.Naked {
			r.add(r.assignments([]*syntax.Assign{assign}), assign.Name.Value)
		} else if m := quotedAssignmentRe().FindStringSubmatch(r.word(assign.Value)); m != nil {
			r.add([]string{m[2] + "=" + m[1] + m[3]}, m[2])
		}
	}
	r.raw = false
}

// quotedAssignmentRe is an assignment as an argument of export and its like.
var quotedAssignmentRe = sync.OnceValue(func() *regexp.Regexp { return regexp.MustCompile(`(?s)^(["'])([A-Za-z_][A-Za-z0-9_]*)=(.*)$`) })

// loopValues writes the values of a loop as assignments.
func (r *commandRenderer) loopValues(loop *syntax.WordIter) {
	names := loop.Names
	if len(names) == 0 && loop.Name != nil {
		names = []*syntax.Lit{loop.Name}
	}
	for _, name := range names {
		for _, item := range loop.Items {
			r.raw = false
			r.add([]string{name.Value + "=" + r.word(item)}, name.Value)
		}
	}
}

func (r *commandRenderer) add(words []string, sets string) {
	if len(words) > 0 {
		r.commands = append(r.commands, parsedCommand{text: strings.Join(words, " "), sets: sets, apart: r.raw})
	}
}

func (r *commandRenderer) assignments(assigns []*syntax.Assign) []string {
	var out []string
	for _, a := range assigns {
		var b strings.Builder
		if a.Name != nil {
			b.WriteString(a.Name.Value)
			if a.Index != nil {
				b.WriteString("[0]")
			}
			if a.Append {
				b.WriteByte('+')
			}
			if !a.Naked {
				b.WriteByte('=')
			}
		}
		if a.Array != nil {
			b.WriteByte('(')
			for i, element := range a.Array.Elems {
				if i > 0 {
					b.WriteByte(' ')
				}
				if element.Value != nil {
					b.WriteString(r.word(element.Value))
				}
			}
			b.WriteByte(')')
		}
		if a.Value != nil {
			b.WriteString(r.word(a.Value))
		}
		if b.Len() > 0 {
			out = append(out, b.String())
		}
	}
	return out
}

func (r *commandRenderer) word(w *syntax.Word) string {
	if w == nil {
		return ""
	}
	var b strings.Builder
	r.parts(&b, w.Parts, false)
	if b.Len() == 0 {
		return "''"
	}
	return b.String()
}

func (r *commandRenderer) parts(b *strings.Builder, parts []syntax.WordPart, quoted bool) {
	for _, part := range parts {
		switch part := part.(type) {
		case *syntax.Lit:
			r.literal(b, part.Value, quoted)
		case *syntax.SglQuoted:
			if part.Dollar {
				b.WriteByte('$')
			}
			b.WriteString("'" + part.Value + "'")
		case *syntax.DblQuoted:
			b.WriteByte('"')
			r.parts(b, part.Parts, true)
			b.WriteByte('"')
		case *syntax.ParamExp:
			b.WriteString(r.parameterText(part))
		case *syntax.CmdSubst:
			// What a substitution runs is a statement of its own.
			b.WriteString("$(:)")
		case *syntax.ProcSubst:
			b.WriteString(part.Op.String() + ":)")
		case *syntax.ArithmExp:
			b.WriteString("$((0))")
		case *syntax.ExtGlob:
			r.literal(b, part.Op.String()+part.Pattern.Value+")", quoted)
		default:
			// A kind of word this does not know hides nothing: it is written as
			// one the rules cannot judge.
			b.WriteString("$(:)")
		}
	}
}

// literal writes text the parser left as it stands in the line, escapes included.
func (r *commandRenderer) literal(b *strings.Builder, text string, quoted bool) {
	text = strings.ReplaceAll(text, "\\\n", "")
	b.WriteString(text)
	if quoted {
		return
	}
	for i := 0; i < len(text); i++ {
		switch text[i] {
		case '\\':
			if i++; i == len(text) {
				b.WriteByte('\\') // at the end of the line it is text, and would join the next
			}
		case '\'', '"', '`', '$', '(', ')', ' ', '\t', '\n', ';', '&', '|', '<', '>':
			r.raw = true
			return
		}
	}
}

// parameterText is a parameter expansion as it stands in the line, unless it holds
// something that quotes, nests or ends a word. Then it is written without its
// operand, and the rules judge either as a value they do not know.
func (r *commandRenderer) parameterText(p *syntax.ParamExp) string {
	if p.Param != nil && (p.Short && p.Index != nil || p.Split != 0 || p.GlobSubst != 0 || p.RcExpand != 0) {
		return "${" + p.Param.Value + "}" // forms of zsh that the scanners do not know
	}
	if text := r.source(p); text != "" {
		if name, ok := strings.CutPrefix(text, "${"); ok {
			name = strings.TrimSuffix(name, "}")
			if !strings.ContainsAny(name, "'\"`\\$(){} \t\r\n;&|<>") {
				return text
			}
		} else if strings.HasPrefix(text, "$") && !strings.ContainsAny(text[1:], "'\"`\\$(){} \t\r\n;&|<>") {
			return text
		}
	}
	if p.Param == nil {
		return "$(:)"
	}
	return "${" + p.Param.Value + ":-}"
}

// addParsed returns d, the answer of the scanners for command, or the refusal the
// parser's reading of it adds.
func (g CommandGate) addParsed(command string, task *dc.Task, taskID string, d Decision) Decision {
	if refusesForWhatItDoes(d) {
		return d
	}
	// What the scanners judged in just these words, so that it counts once.
	judged := map[string]bool{}
	for c := range g.judged {
		judged[clauseKey(c.text)] = true
		judged[clauseKey(withoutSubstitutions(c.text))] = true
	}
	parsed := parseLine(command, g.Time)
	var found []Decision
	for _, c := range parsed.commands {
		known := judged[clauseKey(c.command)]
		if known && c.text == c.command {
			continue
		}
		if g.Time.Up(slowCommands) {
			return d
		}
		one := g.evaluateLine(c.text, task, taskID)
		if refusesForWhatItDoes(one) {
			one.Target = command
			return one
		}
		// The scanners judged a known one too, with the values they found. Only a value
		// they did not find can make a difference, and that is a hard refusal. The
		// assignments in front of a command are no command of the line's, which a list
		// of allowed ones would have to name.
		ofValues := c.text != c.command && (one.Rule == RuleCommandNoLease || one.Rule == RuleCommandNotAllowed)
		if !known && !c.doubtful && !ofValues {
			found = append(found, one)
		}
	}
	if parsed.unread != nil {
		if d.Action == Deny && d.Severity == Hard {
			return d
		}
		why := "A shell parser cannot read this command (" + clipForReason(parsed.unread.Error()) + "), so what it runs was not examined. " +
			"Check its quotes and brackets, or split it into simpler commands."
		if errors.Is(parsed.unread, errTooManyValues) {
			why = fmt.Sprintf("The commands of this line refer to more than %d KiB of values, so not all of them were examined. Split it.", maxParsedText>>10)
		}
		return refusedTwice(d, g.noteHardRules(deny(RuleCommandOperandUnverifiable, why, command, taskID)))
	}
	more, refused := mostImportant(found)
	switch {
	case !refused, d.Action == Deny && (d.Severity == Hard || more.Severity != Hard), d.Action == Warn && more.Action != Deny:
		return d
	}
	more.Target = command
	return refusedTwice(d, more)
}

// refusedTwice returns hard, the refusal another reading of the line adds, and marks
// one for what the gate could not read for the answer it takes the place of. A posture
// may let a soft one pass, and then this one stands alone. The line is not refused for
// this alone, though, so no host may soften it.
func refusedTwice(soft, hard Decision) Decision {
	if hard.Severity != Hard || !IsUnreadableRule(hard.Rule) || soft.Action == Deny && soft.Severity == Hard {
		return hard
	}
	hard.secondReading = true
	if soft.Action == Deny {
		hard.Degraded = append(slices.Clone(hard.Degraded), degradedRefusedTwice)
	}
	return hard
}

// ParsedWrites are the writes the parser's reading of command adds to known, those
// RedirectWritesInRoot found. It leaves out none of the commands the rules judged: the
// scanner of redirections reads a line in its own way. When limit is up it stops, and
// whoever asked refuses the line for the time.
func ParsedWrites(command, root string, known RedirectSet, limit *LineTime) RedirectSet {
	var more RedirectSet
	for _, c := range parseLine(command, limit).commands {
		if limit.Up(slowCommands) {
			return more
		}
		one, err := RedirectWritesInRoot(c.text, root)
		if err != nil {
			one = RedirectSet{Opaque: true} // to a name with an empty value, for one
		}
		more.Targets, more.Deletes = addWrites(more.Targets, more.Deletes, one.Targets, one.Deletes, known.Targets, known.Deletes)
		for _, word := range one.Unjudgeable {
			if !slices.Contains(known.Unjudgeable, word) && !slices.Contains(more.Unjudgeable, word) {
				more.Unjudgeable = append(more.Unjudgeable, word)
			}
		}
		if one.Opaque && !known.Opaque && !more.Opaque {
			more.Opaque, more.OpaqueReason = true, one.OpaqueReason
		}
		if known.Unjudged == "" && more.Unjudged == "" {
			more.Unjudged = one.Unjudged
		}
		for _, sibling := range one.SiblingWrites {
			var had SiblingWrite
			for _, k := range known.SiblingWrites {
				if k.Root == sibling.Root {
					had = k
				}
			}
			at := slices.IndexFunc(more.SiblingWrites, func(s SiblingWrite) bool { return s.Root == sibling.Root })
			if at < 0 {
				more.SiblingWrites = append(more.SiblingWrites, SiblingWrite{Root: sibling.Root})
				at = len(more.SiblingWrites) - 1
			}
			to := &more.SiblingWrites[at]
			to.Targets, to.Deletes = addWrites(to.Targets, to.Deletes, sibling.Targets, sibling.Deletes, had.Targets, had.Deletes)
			if had.Unjudged == "" && to.Unjudged == "" {
				to.Unjudged = sibling.Unjudged
			}
		}
	}
	more.SiblingWrites = slices.DeleteFunc(more.SiblingWrites, func(s SiblingWrite) bool {
		return len(s.Targets) == 0 && s.Unjudged == ""
	})
	return more
}

// addWrites adds to targets those of found that are not known, or that are known
// as removed only and are written here.
func addWrites(targets, deletes, found, removed, known, knownRemoved []string) (allTargets, allDeletes []string) {
	for _, target := range found {
		onlyRemoved := slices.Contains(removed, target)
		if slices.Contains(known, target) && (onlyRemoved || !slices.Contains(knownRemoved, target)) {
			continue
		}
		if !slices.Contains(targets, target) {
			targets = append(targets, target)
			if onlyRemoved {
				deletes = append(deletes, target)
			}
		} else if !onlyRemoved {
			deletes = slices.DeleteFunc(deletes, func(d string) bool { return d == target })
		}
	}
	return targets, deletes
}
