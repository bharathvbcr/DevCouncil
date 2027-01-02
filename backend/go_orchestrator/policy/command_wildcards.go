package policy

import (
	"bufio"
	"cmp"
	"context"
	"errors"
	"io"
	"math/bits"
	"os"
	"path"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/fnmatch"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// A command that writes, restores or deletes files is judged by the paths it
// names, and `git rm -f -- .env` is refused. `git rm -f -- '.e*'` names no
// protected path and removes the same file, so a wildcard is asked two more
// questions, and a whole directory the second of them:
//
//   - Is it aimed at a protected name? That is read off the pattern alone,
//     because the file may appear between this answer and the command.
//   - If it is broad (`*`, `*.json`, `src`), does it reach a credential file
//     that is there now? Refusing every broad pattern would refuse ordinary
//     work, so git is asked which files the command would touch.
//
// A spelling the path rules already refuse is left to them, and so are the
// commands that only change the index (`git reset -- <path>`,
// `git restore --staged`, `git add`): the file itself is not touched.

const (
	// maxWildcardComplaint bounds what is kept of its error text.
	maxWildcardComplaint = 64 << 10
)

// maxWildcardOutput bounds what is read of git's answer: over 100,000 paths.
var maxWildcardOutput int64 = 32 << 20

const nameTheFiles = " Name the files instead of using a pattern."

// gitListedNothing is all a refusal says about a question without an answer. The
// error itself can hold a path of this machine.
const gitListedNothing = "git could not list them"

// wildcardViolation reports a file-changing command in line whose pattern or
// directory reaches a protected path, with the rule that protects it.
func (g CommandGate) wildcardViolation(line string) (RuleID, string) {
	return g.wildcardViolationAt(line, 0)
}

func (g CommandGate) wildcardViolationAt(line string, depth int) (RuleID, string) {
	if depth > maxShellUnwrapDepth {
		return "", ""
	}
	for _, clause := range SplitCommandChain(line) {
		if g.Time.Up(slowCommands) {
			return "", ""
		}
		words := shellWords(clause)
		peel := peelCommand(words)
		if peel.reparse != "" {
			if rule, reason := g.wildcardViolationAt(reparseLine(peel.reparse, peel.reparseRest), depth+1); rule != "" {
				return rule, reason
			}
			continue
		}
		if peel.at < 0 {
			continue
		}
		if payload, ok := peelShellPayloadAt(words, peel.at); ok {
			if rule, reason := g.wildcardViolationAt(payload, depth+1); rule != "" {
				return rule, reason
			}
			continue
		}
		args := words[peel.at+1:]
		if !isGitWord(words[peel.at].text) {
			// The shell expands these before the command sees them, and only
			// where they are not quoted.
			if !slices.ContainsFunc(args, func(word shellWord) bool { return word.expands }) {
				continue
			}
			written := map[string]bool{}
			for _, target := range commandWrites(words, peel.at, args, 0).targets {
				written[target] = true
			}
			for _, word := range args {
				if !word.expands || !written[word.text] || protectedSpelling(word.text) && protectedSpelling(g.settledPath(word.text)) {
					continue
				}
				if rule, reason := aimedPattern(word.text); rule != "" {
					return rule, reason
				}
			}
			continue
		}
		if rule, reason := g.gitPatternViolation(args); rule != "" {
			return rule, reason
		}
	}
	return "", ""
}

func (g CommandGate) gitPatternViolation(args []shellWord) (RuleID, string) {
	at := gitSubcommandAt(args)
	if at < 0 {
		return "", ""
	}
	ask := gitQuestion{root: g.Root, dir: g.Root, sub: args[at].text, args: args[at+1:], time: g.Time}
	dirKnown := true
	for i := 0; i < at; {
		name, value, _, next := stepGitGlobalOption(args, i)
		if name == "-C" {
			into, ok := changeInto(ask.dir, value)
			ask.dir, dirKnown = into, dirKnown && ok
		}
		i = next
	}
	operands := gitWrites(args).targets
	// `git checkout .` and `git checkout '*.go' x`: with no `--` the first word
	// is a path or a branch, and the path rules leave it alone.
	unjudged := ask.firstCheckoutWord()
	if unjudged != "" && !slices.Contains(operands, unjudged) {
		operands = append(operands, unjudged)
		ask.eitherWay = unjudged
	}
	for _, operand := range operands {
		named, judged := operand, operand != unjudged
		if strings.HasPrefix(operand, ":") {
			if judged {
				continue // pathspec magic is refused by the path rules
			}
			named = withoutMagic(operand)
			if rule := protectingRule(path.Clean(named)); rule != "" {
				return rule, "`git checkout` with `" + operand + "` names a protected path."
			}
		}
		cleaned := g.settledPath(named)
		if protectedSpelling(named) && protectedSpelling(cleaned) || judged && cleaned == "." || cleaned == ".." || strings.HasPrefix(cleaned, "../") {
			continue // refused by the path rules, in their own words
		}
		if hasWildcard(named) {
			if rule, reason := aimedPattern(named); rule != "" {
				return rule, reason
			}
		} else if info, err := os.Lstat(ask.onDisk(named)); dirKnown && err == nil && !info.IsDir() {
			continue // one file, already judged by its name
		}
		ask.operands = append(ask.operands, operand)
	}
	if len(ask.operands) == 0 || g.Root == "" {
		return "", "" // nothing broad
	}
	if !dirKnown {
		return ask.unchecked(gitListedNothing)
	}
	if info, err := os.Stat(ask.dir); err != nil || !info.IsDir() {
		return "", "" // nowhere for the command to act
	}
	return ask.reached()
}

// settledPath is the repository path word names, without the `..` and the root
// it may be spelled with. The path rules judge that path, so a spelling that only
// looks as if it led outside (`docs/../docs`, `<root>/docs`) is not refused there.
// One that does lead outside is returned as it is.
func (g CommandGate) settledPath(word string) string {
	cleaned := path.Clean(normalizeSlashes(word))
	if g.Root != "" && filepath.IsAbs(filepath.FromSlash(cleaned)) {
		if inside, outside := NormalizeRepoPath(g.Root, cleaned); !outside {
			return inside
		}
	}
	return cleaned
}

// onDisk is where the path named by a word of the command is.
func (q gitQuestion) onDisk(named string) string {
	named = filepath.FromSlash(path.Clean(normalizeSlashes(named)))
	if filepath.IsAbs(named) {
		return named
	}
	return filepath.Join(q.dir, named)
}

// withoutMagic is the path or pattern behind git's pathspec magic, if any:
// `:(icase,top)x`, `:/x`, `:!x`.
func withoutMagic(operand string) string {
	if !strings.HasPrefix(operand, ":") {
		return operand
	}
	if long, ok := strings.CutPrefix(operand, ":("); ok {
		if _, rest, closed := strings.Cut(long, ")"); closed {
			return rest
		}
	}
	return strings.TrimLeft(operand, ":/!^")
}

// firstCheckoutWord is the word of `git checkout <word> …` that may be a branch
// or a path, when its spelling or the directory it names says path.
func (q gitQuestion) firstCheckoutWord() string {
	if q.sub != "checkout" {
		return ""
	}
	first := ""
	full := parseShaped(q.args, gitCheckoutShape)
	// Neither takes a path, unless a later option takes it back.
	noPaths := createsBranch(full) || full.stands("--detach", "")
	for _, arg := range q.args {
		name, _, _ := strings.Cut(arg.text, "=")
		switch {
		case name == "--" || noPaths && slices.Contains([]string{"-b", "-B", "--orphan", "--detach"}, name):
			return ""
		case first == "" && !strings.HasPrefix(name, "-"):
			first = arg.text
		}
	}
	if first == "" || hasWildcard(first) || strings.HasPrefix(first, ":") {
		return first
	}
	if info, err := os.Stat(q.onDisk(first)); err == nil && info.IsDir() {
		return first
	}
	return ""
}

func hasWildcard(word string) bool { return strings.ContainsAny(word, `*?[\`) }

// aimedPattern reports a pattern whose own characters name a protected path:
// `.e*`, `[.]env`, `config/id_*`. `s*` can match `secrets` and says nothing
// about it; what such a pattern reaches is asked of git instead.
func aimedPattern(pattern string) (RuleID, string) {
	for part := range strings.SplitSeq(pattern, "/") {
		if n := aimedComponent(part); n != nil {
			return n.rule, "The pattern `" + pattern + "` can match `" + strings.TrimPrefix(n.name, anyStem) +
				"`, which is protected." + nameTheFiles
		}
	}
	return "", ""
}

// aimedComponent finds the protected name a component spells. Git's `*` crosses
// a slash, so `config*env` reaches `config/.env`: the component is read from
// each of its `*` as well as from its beginning, and the first that spells a
// name answers.
func aimedComponent(part string) *protectedName {
	if !hasWildcard(part) {
		return nil
	}
	starts := patternStarts(part)
	pattern := readPattern(fnmatch.Fold(part))
	var found *protectedName
	first := len(starts)
	names := protectedNames()
	for i := range names {
		if at := names[i].firstStart(pattern, starts[:first]); at < first {
			found, first = &names[i], at
		}
	}
	return found
}

// patternStart is a place a component is read from, with what is to the right
// of it.
type patternStart struct {
	first   byte
	spelled int  // characters that stand for themselves
	dot     bool // there is a dot somewhere
}

// patternStarts are the beginning of part and each later `*` in it.
func patternStarts(part string) []patternStart {
	closes := setCloses(part)
	spelled := make([]int32, len(part)+1)
	var starts []patternStart
	dot := false
	for i := len(part) - 1; i >= 0; i-- {
		dot = dot || part[i] == '.'
		switch {
		case part[i] == '*' || part[i] == '?' || part[i] == '[' && closes[i] == 0:
			spelled[i] = spelled[i+1]
		case part[i] == '[':
			spelled[i] = spelled[closes[i]+1]
		case part[i] == '\\' && i+1 < len(part):
			spelled[i] = spelled[i+2] + 1
		default:
			spelled[i] = spelled[i+1] + 1
		}
		if i == 0 || part[i] == '*' {
			starts = append(starts, patternStart{part[i], int(spelled[i]), dot})
		}
	}
	slices.Reverse(starts)
	return starts
}

// aimedFrom reports whether what is spelled from start is enough to mean n: at
// least half of a credential name, and more behind a wildcard, where the
// characters could be the middle of any other name, or for the agent's own
// files.
func (n *protectedName) aimedFrom(start patternStart) bool {
	needed := (len(n.name) + 1) / 2
	switch open := strings.IndexByte("*?[", start.first) >= 0; {
	case open && n.rule != RuleSecretPath:
		return false // `*claude*` is a source file as often as a protected one
	case open:
		needed = len(n.name)/2 + 1
	case n.rule != RuleSecretPath && n.name[0] == '.':
		needed = len(n.name)/2 + 1 // `.g*` is not `.git`
	case n.rule != RuleSecretPath:
		needed = (2*len(n.name) + 2) / 3 // `agent*` is not `AGENTS.md`
	}
	// `*.key` is a key; `*key*` is a keyboard.
	if strings.HasPrefix(n.name, anyStem) && !start.dot {
		return false
	}
	// A dot and nothing else asks for every dotfile.
	return start.spelled >= needed || start.first == '.' && start.spelled == 1
}

// anyStem stands for the open part of `*.pem`. No pattern holds it, so only the
// wildcards of one can match it.
const anyStem = "\x00"

type protectedName struct {
	name string // under 64 bytes: a set of its positions is one uint64
	rule RuleID
	// below[c] is the positions of name that hold a byte under c.
	below [257]uint64
}

// protectedNames is the first component of each protected pattern, folded. The
// `.env.*` family is left to `.env`: `*test*` is not aimed at `.env.test`.
var protectedNames = sync.OnceValue(func() []protectedName {
	var out []protectedName
	add := func(rule RuleID, patterns []string) {
		for _, pattern := range patterns {
			first, _, _ := strings.Cut(strings.TrimPrefix(pattern, "**/"), "/")
			if strings.HasPrefix(first, "*") {
				first = anyStem + first[1:]
			}
			name := fnmatch.Fold(first)
			known := slices.ContainsFunc(out, func(n protectedName) bool { return n.name == name && n.rule == rule })
			if !hasWildcard(first) && !known {
				out = append(out, newProtectedName(name, rule))
			}
		}
	}
	add(RuleSecretPath, SecretPathPatterns)
	add(RuleRestrictedPath, RestrictedPathPatterns)
	add(RuleRestrictedPath, PromptInputPatterns)
	return out
})

func newProtectedName(name string, rule RuleID) protectedName {
	n := protectedName{name: name, rule: rule}
	for c := range n.below {
		for at := range len(name) {
			if int(name[at]) < c {
				n.below[c] |= 1 << at
			}
		}
	}
	return n
}

// between is the positions of the name that hold low to high.
func (n *protectedName) between(low, high byte) uint64 { return n.below[int(high)+1] &^ n.below[low] }

// readablePattern is a pattern as git reads a pathspec: `*`, `?`, `[set]`, and a
// backslash that takes the next character as itself.
type readablePattern struct {
	text   string
	closes []int32 // from setCloses; nil when it holds no `[`
	// Reused from name to name; see firstStart.
	matched, held []uint64
}

func readPattern(text string) *readablePattern {
	p := &readablePattern{text: text, matched: make([]uint64, len(text)+1)}
	if strings.Contains(text, "[") {
		p.closes, p.held = setCloses(text), make([]uint64, len(text)+1)
	}
	return p
}

// setCloses is where the `]` of the set that opens at each `[` is, and 0 for
// a `[` that opens none git and this reading agree on: one with no end, or with
// a class such as `[:punct:]`. A `]` that comes first belongs to the set.
func setCloses(text string) []int32 {
	closes := make([]int32, len(text))
	// The next two `]` and the next `[:`, to the right of i.
	next, second, class := 0, 0, len(text)
	for i := len(text) - 1; i >= 0; i-- {
		switch text[i] {
		case ']':
			next, second = i, next
		case '[':
			begins := i + 1
			if begins < len(text) && (text[begins] == '!' || text[begins] == '^') {
				begins++
			}
			end := next
			if next == begins {
				end = second
			}
			if class > end {
				closes[i] = int32(end)
			}
			if i+1 < len(text) && text[i+1] == ':' {
				class = i
			}
		}
	}
	return closes
}

// firstStart is the first of starts from which the pattern can match all of the
// name and is aimed at it, or len(starts). starts may leave out the last ones.
//
// The pattern is read once, from right to left. What of it is to the right of i
// can match the end of the name from some positions on, and that set follows
// from the sets of the characters behind i: so one pass answers for every start
// at once, and a long pattern costs no more than its length. Trying each way to
// spend a `*` instead takes time that grows with its square and beyond.
func (n *protectedName) firstStart(p *readablePattern, starts []patternStart) int {
	const oneBefore = 1 // a character is spent: the match begins one earlier
	text, matched, held := p.text, p.matched, p.held
	all := uint64(1)<<len(n.name) - 1
	found, start := len(starts), strings.Count(text, "*")
	if !strings.HasPrefix(text, "*") {
		start++
	}
	matched[len(text)] = 1 << len(n.name)
	next := 0 // the `]` to the right of i
	for i := len(text) - 1; i >= 0; i-- {
		if held != nil {
			held[i] = n.heldFrom(text, held, i, next)
		}
		rest := matched[min(i+1, len(text))]
		switch c := text[i]; {
		case c == '*':
			matched[i] = 1<<bits.Len64(rest) - 1
		case c == '?':
			matched[i] = rest >> oneBefore
		case c == '[' && p.closes[i] == 0:
			matched[i] = all | 1<<len(n.name) // unreadable: a doubt is a refusal
		case c == '[':
			set := held[i+1]
			if text[i+1] == '!' || text[i+1] == '^' {
				set = all &^ held[i+2]
			}
			matched[i] = matched[p.closes[i]+1] >> oneBefore & set
		case c == '\\' && i+1 < len(text):
			matched[i] = matched[i+2] >> oneBefore & n.between(text[i+1], text[i+1])
		default:
			matched[i] = rest >> oneBefore & n.between(c, c)
		}
		if text[i] == ']' {
			next = i
		}
		if i == 0 || text[i] == '*' {
			start--
			if start < len(starts) && matched[i]&1 != 0 && n.aimedFrom(starts[start]) {
				found = start
			}
		}
	}
	return found
}

// heldFrom is the positions of the name that a set holds, for the part of the
// set from i to its `]` at end; held has the answers to the right of i.
func (n *protectedName) heldFrom(text string, held []uint64, i, end int) uint64 {
	if end == 0 {
		return 0
	}
	if text[i] == '\\' && i+1 < end {
		i++
	}
	low, high, after := text[i], text[i], i+1
	if i+2 < end && text[i+1] == '-' {
		high, after = text[i+2], i+3
	}
	set := n.between(low, high)
	if after < end {
		set |= held[after]
	}
	return set
}

// gitQuestion is one broad git command, as it is put to `git ls-files`.
type gitQuestion struct {
	root     string      // the gate's
	dir      string      // where it runs
	sub      string      // the subcommand
	args     []shellWord // what follows it
	operands []string    // the paths and patterns nobody has judged yet
	// eitherWay is the one of operands that stands where checkout takes a
	// revision too, or "". Git reads it as the one that is there when it runs, and
	// an earlier command of the line may have moved the other away.
	eitherWay string
	time      *LineTime
}

// reached asks git which files the command would change and reports the first
// protected one. An answer that did not come, or was cut short, is a refusal:
// nobody knows what the command would touch.
//
// The line is asked about in each way it can be read, and one that reaches a
// protected file is enough: files of the revision they are restored from count,
// and a word that may be a revision or a path is asked about as both.
func (q gitQuestion) reached() (RuleID, string) {
	first := q.source()
	rule, reason, known := q.reachedIn(first)
	if rule != "" {
		return rule, reason
	}
	if !known || q.eitherWay != "" {
		paths := q
		if first != "" && !slices.Contains(q.operands, first) {
			// No revision, so a path, or an error git reports itself.
			paths.operands = append(slices.Clone(q.operands), first)
		}
		rule, reason, answered := paths.list()
		if !answered && rule == "" {
			return paths.unchecked(gitListedNothing)
		}
		if rule != "" {
			return rule, reason
		}
	}
	// That is one reading of the options. Git may read another revision in them.
	source, explicit := q.revision()
	if source == "" || source == first && known {
		return "", ""
	}
	spelled, resolved, answered := q.resolve(source)
	if !answered {
		return q.unchecked(gitListedNothing)
	}
	if resolved && spelled != first {
		if rule, reason, known := q.reachedIn(spelled); known || rule != "" {
			return rule, reason
		}
	}
	// Git takes nothing from a revision that is not there. An earlier command of
	// the line may still make it, and then nobody has seen what is in it.
	if explicit && !(source == "-" && q.sub == "checkout") {
		return RuleSecretPath, q.named() + " could not be checked for protected files (git knows no revision `" + clipForReason(source) +
			"` yet). Run what creates it first, as a command of its own."
	}
	return "", ""
}

// reachedIn is reached for files taken from the revision source. known is false
// when git knows no such revision, or nothing is taken from it.
func (q gitQuestion) reachedIn(source string) (rule RuleID, reason string, known bool) {
	if q.eitherWay != "" { // here it is the revision
		q.operands = slices.DeleteFunc(slices.Clone(q.operands), func(operand string) bool { return operand == q.eitherWay })
	}
	if source == "" || len(q.operands) == 0 {
		return "", "", false
	}
	return q.list("--with-tree=" + source)
}

// revision is the one git takes the files from, by its own reading of the
// options. explicit is whether the word can be nothing else: the value of
// `restore --source`, or what stands before the `--` of checkout. A word whose
// value the gate does not know is left out, and the index alone is asked about.
func (q gitQuestion) revision() (word string, explicit bool) {
	switch q.sub {
	case "restore":
		for _, opt := range parseShaped(q.args, gitRestoreShape).seen {
			if opt.name == "-s" || opt.name == "--source" {
				word, explicit = opt.value, true // the last one counts
			}
		}
	case "checkout":
		p := parseShaped(q.args, gitCheckoutShape)
		if len(p.operands) == 0 {
			return "", false
		}
		word = p.operands[0]
		explicit = p.operandAt[0] < p.end
		if !explicit && p.end >= 0 {
			return "", false // it is a path
		}
	}
	word = strings.ReplaceAll(word, unpeeledMark, "")
	if hasExpansion(word) {
		return "", false
	}
	return word, explicit
}

// resolve spells source for `git ls-files`, which knows neither the `-` of
// checkout nor the `A...B` of both commands. Any other word is returned as it is.
// resolved is false when there is no such commit. answered is false when git did
// not say in time, or knows the name of a commit it does not have: in a partial
// clone the command itself would fetch that one.
func (q gitQuestion) resolve(source string) (revision string, resolved, answered bool) {
	if source == "-" && q.sub == "checkout" {
		return "@{-1}", true, true
	}
	one, other, symmetric := strings.Cut(source, "...")
	if !symmetric {
		return source, true, true
	}
	one, other = cmp.Or(one, "HEAD"), cmp.Or(other, "HEAD")
	if strings.HasPrefix(one, "-") || strings.HasPrefix(other, "-") {
		return "", false, true // no revision begins like an option
	}
	dir, err := inFull(q.dir)
	if err != nil {
		return "", false, false
	}
	ctx, cancel := context.WithTimeout(context.Background(), q.time.left())
	defer cancel()
	late := func() (string, bool, bool) {
		// The line is refused for the time, if it has an allowance.
		return "", false, q.time.stopped(slowAnswer)
	}
	git, err := findGit(ctx, q.root, dir)
	switch {
	case ctx.Err() != nil:
		return late()
	case err != nil:
		return "", false, false
	}
	cmd := gitCommand(ctx, git, askingGitEnv(), "-C", dir, "merge-base", "--all", one, other)
	cmd.WaitDelay = time.Second
	bases, complaint := &proc.CappedBuffer{Limit: maxWildcardComplaint}, &proc.CappedBuffer{Limit: maxWildcardComplaint}
	cmd.Stdout, cmd.Stderr = bases, complaint
	err, timedOut := proc.RunBounded(ctx, cmd.Run)
	if timedOut || ctx.Err() != nil {
		return late()
	}
	// Git takes files from a merge base only when there is exactly one.
	base := strings.TrimSpace(bases.String())
	said := complaint.String()
	answered = err == nil || !strings.Contains(said, "fatal:") || strings.Contains(said, "Not a valid object name")
	return base, err == nil && isObjectID(base), answered
}

// askingGitEnv is the environment of a git that is only asked something. Such a
// git does not fetch what a partial clone lacks: a fetch runs the programs the
// repository's configuration names, core.sshCommand for one. A git before 2.45
// may not know GIT_NO_LAZY_FETCH, so no way to fetch is allowed either.
func askingGitEnv() []string {
	return append(slices.DeleteFunc(os.Environ(), func(pair string) bool {
		return strings.HasPrefix(pair, "GIT_")
	}), "GIT_OPTIONAL_LOCKS=0", "GIT_TERMINAL_PROMPT=0", "GIT_NO_LAZY_FETCH=1", "GIT_ALLOW_PROTOCOL=none", "LC_ALL=C")
}

func (q gitQuestion) unchecked(why string) (RuleID, string) {
	return RuleSecretPath, q.named() + " could not be checked for protected files (" + why + ")." + nameTheFiles
}

func (q gitQuestion) named() string {
	return "`git " + q.sub + "` with `" + strings.Join(q.operands, "` `") + "`"
}

// source is the revision checkout or restore takes the files from, when the
// line spells one and its options are in full; revision knows the others.
func (q gitQuestion) source() string {
	word := ""
	switch q.sub {
	case "restore":
		p := parseOptArgs(q.args, "s", "source", "conflict", "unmerged")
		word = p.opts["-s"] + p.opts["--source"]
	case "checkout":
		for _, arg := range q.args {
			if !strings.HasPrefix(arg.text, "-") {
				word = arg.text
			}
			if word != "" || arg.text == "--" {
				break
			}
		}
	}
	if hasExpansion(word) || word != q.eitherWay && slices.Contains(q.operands, word) {
		return ""
	}
	return word
}

// list runs `git ls-files` for the operands and stops at the first protected
// path. answered is false when git refused the question; what ran past the bound,
// and a revision git knows but cannot read, as in a partial clone, is reported as
// a refusal here, and what took too long is noted in time.
func (q gitQuestion) list(extra ...string) (rule RuleID, reason string, answered bool) {
	// `ls-files` starts a program of the repository's choosing only for the
	// filesystem monitor. The question is the widest reading of the operands,
	// so no --icase-pathspecs, GIT_GLOB_PATHSPECS=1 or the like on the line can
	// make the command reach a file this did not ask about.
	dir, noDir := inFull(q.dir)
	argv := append([]string{"-C", dir, "-c", "core.fsmonitor=false", "--icase-pathspecs", "ls-files", "-z", "--full-name"}, extra...)
	if q.sub == "clean" {
		argv = append(argv, cleanSelection(q.args)...)
	}
	argv = append(append(argv, "--"), q.operands...)
	for _, operand := range q.operands {
		// Read as a glob, `**/` also matches nothing at all.
		if strings.Contains(operand, "**/") {
			argv = append(argv, strings.ReplaceAll(operand, "**/", "*"))
		}
	}

	unchecked := func(why string) (RuleID, string, bool) {
		rule, reason := q.unchecked(why)
		return rule, reason, false
	}
	if noDir != nil {
		return unchecked(gitListedNothing)
	}
	// A line can hold thousands of commands that ask, so they share its time.
	late := func() (RuleID, string, bool) {
		if q.time.stopped(slowAnswer) {
			return "", "", true // refused for the time (LineTime.TimeRefusal)
		}
		return unchecked("git took longer than it may")
	}
	left := q.time.left()
	if left <= 0 {
		return late()
	}
	ctx, cancel := context.WithTimeout(context.Background(), left)
	defer cancel()
	git, err := findGit(ctx, q.root, dir)
	switch {
	case ctx.Err() != nil:
		return late()
	case err != nil:
		return unchecked(gitListedNothing)
	}
	// Stopping git early is not the deadline, which RunBounded watches.
	running, stop := context.WithCancel(ctx)
	defer stop()
	cmd := gitCommand(running, git, askingGitEnv(), argv...)
	cmd.WaitDelay = time.Second
	complaint := &proc.CappedBuffer{Limit: maxWildcardComplaint}
	cmd.Stderr = complaint
	// Whether an operand names a folder of secrets is asked once, not per file.
	namesSecretFolder := sync.OnceValue(q.namesSecretFolder)
	// Set by the call below, and read only when it has returned in time.
	var secret string
	var truncated bool
	var failed error
	// Reading is inside the bound: a program git started can hold the pipe open
	// after git is gone.
	err, timedOut := proc.RunBounded(ctx, func() error {
		out, err := cmd.StdoutPipe()
		if err != nil {
			failed = err
			return nil
		}
		if err := cmd.Start(); err != nil {
			failed = err
			return nil
		}
		bounded := &io.LimitedReader{R: out, N: maxWildcardOutput}
		paths := bufio.NewReader(bounded)
		for {
			name, readErr := paths.ReadString(0)
			if readErr != nil {
				break
			}
			name = strings.TrimSuffix(name, "\x00")
			if holdsCredentials(name, namesSecretFolder) {
				secret = name
				stop()
				_ = cmd.Wait() // stopped on purpose: the answer is already known
				return nil
			}
		}
		truncated = bounded.N <= 0
		if truncated {
			stop()
		}
		return cmd.Wait()
	})
	switch {
	case timedOut:
		return late()
	case failed != nil:
		return unchecked(gitListedNothing)
	case secret != "":
		return RuleSecretPath, q.named() + " reaches `" + secret + "`, which may hold credentials. " +
			"List the paths you want without that one, such as `git " + q.sub + " -- <folder>`.", true
	case truncated:
		return unchecked("it reaches too many files")
	case errors.Is(ctx.Err(), context.DeadlineExceeded):
		return late()
	case err != nil && strings.Contains(complaint.String(), "not a git repository"):
		return "", "", true // the command itself has nothing to act on
	case err != nil && slices.ContainsFunc(extra, func(arg string) bool { return strings.HasPrefix(arg, "--with-tree=") }) &&
		!strings.HasSuffix(strings.TrimSpace(complaint.String()), " not found."):
		return unchecked("git could not read the revision")
	case err != nil:
		return "", "", false
	}
	return "", "", true
}

// cleanSelection is which untracked files `git clean` with these options
// removes. Tracked files are never among them.
func cleanSelection(args []shellWord) []string {
	p := readGitArgs(args, gitCleanShape, "e", "exclude")
	switch {
	case p.plain.has("-X") != p.full.has("-X"): // one of them is the value of a shortened --exclude
		return []string{"--others"}
	case p.plain.has("-X"):
		return []string{"--others", "--ignored", "--exclude-standard"}
	case p.plain.has("-x") || p.full.has("-x"):
		return []string{"--others"}
	}
	return []string{"--others", "--exclude-standard"}
}

// environmentTemplates are the `.env.*` files that are committed on purpose and
// hold no values. Named on their own they are still refused; `git checkout .`
// is not, for having one in the repository.
var environmentTemplates = []string{".env.example", ".env.sample", ".env.template", ".env.dist"}

// credentialFiles are the secret patterns that say what a file is, not which
// folder it is in.
var credentialFiles = sync.OnceValue(func() []string {
	return slices.DeleteFunc(slices.Clone(SecretPathPatterns), func(pattern string) bool {
		return strings.HasSuffix(pattern, "/**")
	})
})

// holdsCredentials is what a broad command may not reach. A folder named
// `secrets` is as often source code, so what is in one counts only when the
// command names that folder, and the agent's own configuration and prompt files
// only by name: `git checkout .` would be refused nearly everywhere otherwise.
func holdsCredentials(name string, namesSecretFolder func() bool) bool {
	mt := matcherOf(nil)
	if slices.Contains(environmentTemplates, fnmatch.Fold(path.Base(name))) || !mt.anyFold(SecretPathPatterns, name) {
		return false
	}
	return mt.anyFold(credentialFiles(), name) || namesSecretFolder()
}

func (q gitQuestion) namesSecretFolder() bool {
	return slices.ContainsFunc(q.operands, func(operand string) bool {
		return matcherOf(nil).anyFold(SecretPathPatterns, path.Clean(normalizeSlashes(withoutMagic(operand)))+"/x")
	})
}

// protectingRule is the rule that protects a repository path, or "".
func protectingRule(name string) RuleID {
	mt := matcherOf(nil)
	switch {
	case mt.anyFold(SecretPathPatterns, name):
		return RuleSecretPath
	case matchesRestricted(mt, name) || IsPromptInput(name):
		return RuleRestrictedPath
	}
	return ""
}
