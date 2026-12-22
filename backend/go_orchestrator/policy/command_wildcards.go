package policy

import (
	"bufio"
	"bytes"
	"context"
	"errors"
	"io"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/fnmatch"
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
	// wildcardTimeout bounds asking git what a broad pattern reaches.
	wildcardTimeout = 3 * time.Second
	// maxWildcardOutput bounds what is read of its answer: over 100,000 paths.
	maxWildcardOutput = 32 << 20
)

const nameTheFiles = " Name the files instead of using a pattern."

// wildcardViolation reports a file-changing command in line whose pattern or
// directory reaches a protected path, with the rule that protects it.
func (g CommandGate) wildcardViolation(line string) (RuleID, string) {
	for _, clause := range SplitCommandChain(line) {
		words := shellWords(clause)
		peel := peelCommand(words)
		if peel.reparse != "" {
			if rule, reason := g.wildcardViolation(reparseLine(peel.reparse, peel.reparseRest)); rule != "" {
				return rule, reason
			}
			continue
		}
		if peel.at < 0 {
			continue
		}
		args := words[peel.at+1:]
		if !isGitWord(words[peel.at].text) {
			// The shell expands these before the command sees them, and only
			// where they are not quoted.
			written := commandWrites(words, peel.at, args, 0)
			for _, word := range args {
				if !word.expands || !slices.Contains(written.targets, word.text) || protectedSpelling(word.text) {
					continue
				}
				if rule, reason := aimedPattern(word.text); rule != "" {
					return rule, reason
				}
			}
			continue
		}
		if rule, reason := gitPatternViolation(g.Root, args); rule != "" {
			return rule, reason
		}
	}
	return "", ""
}

func gitPatternViolation(root string, args []shellWord) (RuleID, string) {
	at := gitSubcommandAt(args)
	if at < 0 {
		return "", ""
	}
	ask := gitQuestion{dir: root, sub: args[at].text, args: args[at+1:]}
	for i := 0; i < at; {
		name, value, _, next := stepGitGlobalOption(args, i)
		switch {
		case name == "-C" && filepath.IsAbs(value):
			ask.dir = value
		case name == "-C":
			ask.dir = filepath.Join(ask.dir, filepath.FromSlash(value))
		}
		i = next
	}
	operands := gitWrites(args).targets
	// `git checkout .` and `git checkout '*.go' x`: with no `--` the first word
	// is a path or a branch, and the path rules leave it alone.
	unjudged := ask.firstCheckoutWord()
	if unjudged != "" && !slices.Contains(operands, unjudged) {
		operands = append(operands, unjudged)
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
		cleaned := path.Clean(normalizeSlashes(named))
		if protectedSpelling(named) || judged && cleaned == "." || cleaned == ".." || strings.HasPrefix(cleaned, "../") {
			continue // refused by the path rules, in their own words
		}
		if hasWildcard(named) {
			if rule, reason := aimedPattern(named); rule != "" {
				return rule, reason
			}
		} else if info, err := os.Lstat(filepath.Join(ask.dir, filepath.FromSlash(cleaned))); err == nil && !info.IsDir() {
			continue // one file, already judged by its name
		}
		ask.operands = append(ask.operands, operand)
	}
	if info, err := os.Stat(ask.dir); len(ask.operands) == 0 || root == "" || err != nil || !info.IsDir() {
		return "", "" // nothing broad, or nowhere for the command to act
	}
	return ask.reached()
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
	for _, arg := range q.args {
		name, _, _ := strings.Cut(arg.text, "=")
		switch {
		case slices.Contains([]string{"--", "-b", "-B", "--orphan", "--detach"}, name):
			return ""
		case first == "" && !strings.HasPrefix(name, "-"):
			first = arg.text
		}
	}
	if first == "" || hasWildcard(first) || strings.HasPrefix(first, ":") {
		return first
	}
	if info, err := os.Stat(filepath.Join(q.dir, filepath.FromSlash(first))); err == nil && info.IsDir() {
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
		n, aimed := aimedComponent(part)
		// Git's `*` crosses a slash, so `config*env` reaches `config/.env`.
		for i := 1; !aimed && i < len(part); i++ {
			if part[i] == '*' {
				n, aimed = aimedComponent(part[i:])
			}
		}
		if aimed {
			return n.rule, "The pattern `" + pattern + "` can match `" + strings.TrimPrefix(n.name, anyStem) +
				"`, which is protected." + nameTheFiles
		}
	}
	return "", ""
}

// aimedComponent finds the protected name a component spells: at least half of a
// credential name, and more behind a wildcard, where the characters could be
// the middle of any other name, or for the agent's own files.
func aimedComponent(part string) (protectedName, bool) {
	if !hasWildcard(part) {
		return protectedName{}, false
	}
	folded, spelled := fnmatch.Fold(part), ordinaryCharacters(part)
	open := strings.ContainsRune("*?[", rune(part[0]))
	// A dot and nothing else asks for every dotfile.
	dotfiles := part[0] == '.' && spelled == 1
	for _, n := range protectedNames {
		needed := (len(n.name) + 1) / 2
		switch {
		case open && n.rule != RuleSecretPath:
			continue // `*claude*` is a source file as often as a protected one
		case open:
			needed = len(n.name)/2 + 1
		case n.rule != RuleSecretPath && n.name[0] == '.':
			needed = len(n.name)/2 + 1 // `.g*` is not `.git`
		case n.rule != RuleSecretPath:
			needed = (2*len(n.name) + 2) / 3 // `agent*` is not `AGENTS.md`
		}
		// `*.key` is a key; `*key*` is a keyboard.
		if strings.HasPrefix(n.name, anyStem) && !strings.Contains(part, ".") {
			continue
		}
		if (spelled >= needed || dotfiles) && globMatch(folded, n.name) {
			return n, true
		}
	}
	return protectedName{}, false
}

// ordinaryCharacters counts the characters of a pattern that stand for
// themselves.
func ordinaryCharacters(pattern string) int {
	count := 0
	for pattern != "" {
		switch pattern[0] {
		case '*', '?':
		case '[':
			if _, rest, ok := cutSet(pattern); ok {
				pattern = rest
				continue
			}
		case '\\':
			if len(pattern) > 1 {
				pattern = pattern[1:]
			}
			count++
		default:
			count++
		}
		pattern = pattern[1:]
	}
	return count
}

// anyStem stands for the open part of `*.pem`. No pattern holds it, so only the
// wildcards of one can match it.
const anyStem = "\x00"

type protectedName struct {
	name string
	rule RuleID
}

// protectedNames is the first component of each protected pattern, folded. The
// `.env.*` family is left to `.env`: `*test*` is not aimed at `.env.test`.
var protectedNames = func() []protectedName {
	var out []protectedName
	add := func(rule RuleID, patterns []string) {
		for _, pattern := range patterns {
			first, _, _ := strings.Cut(strings.TrimPrefix(pattern, "**/"), "/")
			if strings.HasPrefix(first, "*") {
				first = anyStem + first[1:]
			}
			entry := protectedName{fnmatch.Fold(first), rule}
			if !hasWildcard(first) && !slices.Contains(out, entry) {
				out = append(out, entry)
			}
		}
	}
	add(RuleSecretPath, SecretPathPatterns)
	add(RuleRestrictedPath, RestrictedPathPatterns)
	add(RuleRestrictedPath, PromptInputPatterns)
	return out
}()

// globMatch reports whether pattern can match all of name, as git reads a
// pathspec: `*`, `?`, `[set]`, and a backslash that takes the next character as
// itself. A set it cannot read matches, so a doubt is a refusal.
func globMatch(pattern, name string) bool {
	for pattern != "" {
		switch pattern[0] {
		case '*':
			pattern = strings.TrimLeft(pattern, "*")
			for i := range len(name) + 1 {
				if globMatch(pattern, name[i:]) {
					return true
				}
			}
			return false
		case '?':
			if name == "" {
				return false
			}
			pattern, name = pattern[1:], name[1:]
		case '[':
			set, rest, ok := cutSet(pattern)
			if !ok {
				return true
			}
			if name == "" || !setHolds(set, name[0]) {
				return false
			}
			pattern, name = rest, name[1:]
		default:
			if pattern[0] == '\\' && len(pattern) > 1 {
				pattern = pattern[1:]
			}
			if name == "" || pattern[0] != name[0] {
				return false
			}
			pattern, name = pattern[1:], name[1:]
		}
	}
	return name == ""
}

// cutSet splits `[set]rest`. A `]` that comes first belongs to the set.
func cutSet(pattern string) (set, rest string, ok bool) {
	start := 1
	if start < len(pattern) && (pattern[start] == '!' || pattern[start] == '^') {
		start++
	}
	if start < len(pattern) && pattern[start] == ']' {
		start++
	}
	if start > len(pattern) {
		return "", "", false
	}
	end := strings.IndexByte(pattern[start:], ']')
	if end < 0 || strings.Contains(pattern[1:start+end], "[:") {
		return "", "", false
	}
	return pattern[1 : start+end], pattern[start+end+1:], true
}

func setHolds(set string, c byte) bool {
	negated := strings.HasPrefix(set, "!") || strings.HasPrefix(set, "^")
	if negated {
		set = set[1:]
	}
	held := false
	for i := 0; i < len(set); i++ {
		if set[i] == '\\' && i+1 < len(set) {
			i++
		}
		low, high := set[i], set[i]
		if i+2 < len(set) && set[i+1] == '-' {
			high = set[i+2]
			i += 2
		}
		held = held || low <= c && c <= high
	}
	return held != negated
}

// gitQuestion is one broad git command, as it is put to `git ls-files`.
type gitQuestion struct {
	dir      string      // where it runs
	sub      string      // the subcommand
	args     []shellWord // what follows it
	operands []string    // the paths and patterns nobody has judged yet
}

// reached asks git which files the command would change and reports the first
// protected one. An answer that did not come, or was cut short, is a refusal:
// nobody knows what the command would touch.
func (q gitQuestion) reached() (RuleID, string) {
	if source := q.source(); source != "" {
		// Files of the revision they are restored from count too. A word that
		// is no revision is a path, or an error git reports itself.
		if rule, reason, answered := q.list("--with-tree=" + source); answered || rule != "" {
			return rule, reason
		}
		q.operands = append(q.operands, source)
	}
	rule, reason, answered := q.list()
	if !answered && rule == "" {
		return RuleSecretPath, q.named() + " could not be checked for protected files (git could not list them)." + nameTheFiles
	}
	return rule, reason
}

func (q gitQuestion) named() string {
	return "`git " + q.sub + "` with `" + strings.Join(q.operands, "` `") + "`"
}

// source is the revision checkout or restore takes the files from, when the
// line spells one.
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
	if hasExpansion(word) || slices.Contains(q.operands, word) {
		return ""
	}
	return word
}

// list runs `git ls-files` for the operands and stops at the first protected
// path. answered is false when git refused the question; what took too long or
// ran past the bound is reported as a refusal here.
func (q gitQuestion) list(extra ...string) (rule RuleID, reason string, answered bool) {
	// `ls-files` starts a program of the repository's choosing only for the
	// filesystem monitor. The question is the widest reading of the operands,
	// so no --icase-pathspecs, GIT_GLOB_PATHSPECS=1 or the like on the line can
	// make the command reach a file this did not ask about.
	argv := append([]string{"-C", q.dir, "-c", "core.fsmonitor=false", "--icase-pathspecs", "ls-files", "-z", "--full-name"}, extra...)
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

	ctx, cancel := context.WithTimeout(context.Background(), wildcardTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, "git", argv...)
	cmd.WaitDelay = time.Second
	cmd.Env = append(slices.DeleteFunc(os.Environ(), func(pair string) bool {
		return strings.HasPrefix(pair, "GIT_")
	}), "GIT_OPTIONAL_LOCKS=0", "GIT_TERMINAL_PROMPT=0", "LC_ALL=C")
	var complaint bytes.Buffer
	cmd.Stderr = &complaint
	unchecked := func(why string) (RuleID, string, bool) {
		return RuleSecretPath, q.named() + " could not be checked for protected files (" + why + ")." + nameTheFiles, false
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		return unchecked(err.Error())
	}
	if err := cmd.Start(); err != nil {
		return unchecked(err.Error())
	}
	bounded := &io.LimitedReader{R: out, N: maxWildcardOutput}
	paths := bufio.NewReader(bounded)
	for {
		name, readErr := paths.ReadString(0)
		if readErr != nil {
			break
		}
		name = strings.TrimSuffix(name, "\x00")
		if q.holdsCredentials(name) {
			cancel()
			_ = cmd.Wait() // stopped on purpose: the answer is already known
			return RuleSecretPath, q.named() + " reaches `" + name + "`, which may hold credentials. " +
				"List the paths you want without that one, such as `git " + q.sub + " -- <folder>`.", true
		}
	}
	truncated := bounded.N <= 0
	if truncated {
		cancel()
	}
	err = cmd.Wait()
	switch {
	case truncated:
		return unchecked("it reaches too many files")
	case errors.Is(ctx.Err(), context.DeadlineExceeded):
		return unchecked("git took longer than " + wildcardTimeout.String())
	case err != nil && strings.Contains(complaint.String(), "not a git repository"):
		return "", "", true // the command itself has nothing to act on
	case err != nil:
		return "", "", false
	}
	return "", "", true
}

// cleanSelection is which untracked files `git clean` with these options
// removes. Tracked files are never among them.
func cleanSelection(args []shellWord) []string {
	p := parseOptArgs(args, "e", "exclude")
	switch {
	case p.has("-X"):
		return []string{"--others", "--ignored", "--exclude-standard"}
	case p.has("-x"):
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
var credentialFiles = slices.DeleteFunc(slices.Clone(SecretPathPatterns), func(pattern string) bool {
	return strings.HasSuffix(pattern, "/**")
})

// holdsCredentials is what a broad command may not reach. A folder named
// `secrets` is as often source code, so what is in one counts only when the
// command names that folder, and the agent's own configuration and prompt files
// only by name: `git checkout .` would be refused nearly everywhere otherwise.
func (q gitQuestion) holdsCredentials(name string) bool {
	mt := matcherOf(nil)
	if slices.Contains(environmentTemplates, fnmatch.Fold(path.Base(name))) || !mt.anyFold(SecretPathPatterns, name) {
		return false
	}
	return mt.anyFold(credentialFiles, name) || slices.ContainsFunc(q.operands, func(operand string) bool {
		return mt.anyFold(SecretPathPatterns, path.Clean(normalizeSlashes(withoutMagic(operand)))+"/x")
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
