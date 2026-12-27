package policy

import (
	"fmt"
	"os"
	"path"
	"path/filepath"
	"strings"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/safefile"
)

// nonReadingCommands are command words that take a path without reading its
// contents: they print it, list it, test it, or change its metadata. Naming
// `.env` to one of them — `echo .env >> .gitignore` — is not a read.
var nonReadingCommands = map[string]bool{
	"echo": true, "printf": true, "ls": true, "stat": true, "test": true,
	"[": true, "[[": true, "rm": true, "mkdir": true, "touch": true,
	"chmod": true, "chown": true, "true": true, "false": true,
}

// gitContentSubcommands are the git subcommands that print file or tree
// contents. Every allowlisted content-printing subcommand (plus unmodelled
// plumbing subcommands as defense in depth) has its operands checked against
// credential paths here.
var gitContentSubcommands = map[string]bool{
	"cat-file": true, "grep": true, "blame": true, "annotate": true,
	"ls-tree": true, "diff": true, "log": true, "show": true, "whatchanged": true,
	"archive": true, "format-patch": true, "difftool": true,
	"diff-tree": true, "diff-files": true, "diff-index": true,
	"fast-export": true, "reflog": true, "stash": true,
}

// fileReaders are the commands whose operands are always files they read or
// copy. An operand of theirs that a command substitution chooses (`cat
// $(pick)`) cannot be judged, and is refused rather than guessed at. A
// variable (`cat $F`) is judged by its literal text once expandBindings has
// substituted what it can; see carriesSubstitution.
var fileReaders = map[string]bool{
	"cat": true, "head": true, "tail": true, "less": true, "more": true,
	"tac": true, "nl": true, "base64": true, "xxd": true, "od": true,
	"hexdump": true, "strings": true, "cp": true, "dd": true, "source": true, ".": true,
	"jq": true, "cmp": true, "sed": true,
}

// maxGlobMatchesJudged bounds what one wildcard operand is expanded to.
const maxGlobMatchesJudged = 1024

// secretOperandViolation reports why a clause names a credential file as
// something to read, or "" when it does not.
//
// It reads the clause the way every rung here does — shellWords, so quotes are
// removed as sh removes them — and judges each operand, the value of a
// `--opt=value` or `of=value` word, and the target of an input redirection
// (`< .env`). An operand is judged by classifyReadOperand, which follows
// symlinks inside the root, and a wildcard is expanded against the working tree
// so `cat .e*` is judged as the file it matches. Output redirections are not
// reads and are left to the write rungs.
//
// What it cannot see is the same boundary the other rungs have: a script on
// disk, an interpreter's own argument (`python -c "open('.env')"`), an
// expansion outside fileReaders. It is a rung against the plain commands, which
// is where the credential was actually read from.
//
// unverifiable is true when the reason is not a credential spelling but an
// operand the gate cannot resolve (see unboundOperand): a credential refusal
// elsewhere in the clause takes precedence over it.
func secretOperandViolation(clause, root string, limit *LineTime) (reason string, unverifiable bool) {
	words := shellWords(clause)
	peel := peelCommand(words)
	// The line a wrapper parses itself (env -S) is judged as a clause of its
	// own. The clause as written is judged too, as before the wrapper table
	// (every word after the first wrapper): its redirections, and the words
	// after the string as the shell spells them (a glob, an unbound variable),
	// which the reparse sees only quoted.
	reparsedReason := ""
	if peel.reparse != "" {
		if reason, unverifiable := secretOperandViolation(reparseLine(peel.reparse, peel.reparseRest), root, limit); reason != "" {
			if !unverifiable {
				return reason, false
			}
			reparsedReason = reason
		}
	}
	// An option the wrapper table does not describe leaves the command behind
	// it unknowable. The clause is then read as before the table existed
	// (readerBehindWrapper from the first wrapper, every later word judged), so
	// a spelled credential is still the hard refusal, and the unknown option is
	// only the unverifiable reason when nothing harder fires.
	commandAt, unknownReason := peel.at, reparsedReason
	if peel.reparse != "" {
		commandAt = -1
	}
	if peel.unknown != "" {
		commandAt = -1
		unknownReason = fmt.Sprintf("a wrapper is handed an option (`%s`) the gate cannot step over to the command it runs, "+
			"so that command's operands were not judged. Spell the command without the wrapper, or use an option "+
			"the gate knows.", peel.unknown)
	}
	if peel.computed != "" {
		commandAt = -1
		unknownReason = fmt.Sprintf("a wrapper runs a command the shell computes (`%s`), so which program runs, and "+
			"which of the later words it reads, cannot be told. Spell the command out.", peel.computed)
	}
	at, judgedFrom := readerBehindWrapper(words, commandAt)
	if at < 0 && peel.computed != "" {
		// No word names the program. Every word after the computed one may be
		// what it reads, so each is judged as a reader's operand: a spelled
		// credential stays the hard refusal rather than the unverifiable one.
		// The computed word is judged too: `nice .e*` runs whatever .e*
		// matches.
		at, judgedFrom = peel.computedAt, peel.computedAt-1
	}
	framing := isBoundedShellCompoundFraming(clause)

	command, gitSub := "", ""
	effectiveGitRoot := root
	if at >= 0 {
		command = filepath.Base(words[at].text)
		if isGitWord(words[at].text) {
			command = "git"
			gitSub = gitSubcommand(words[at+1:])
			if gitRoot, _, escaped := resolveGitClauseWorktree(words, at, root); !escaped && gitRoot != "" {
				effectiveGitRoot = gitRoot
			}
		}
	}

	// Operands the command writes and does not read. cp's destination, tee's
	// files and sed -i's targets change a file without printing it; the write
	// rungs judge them under path.secret, and calling them a read would both
	// misname the refusal and displace the write rule that is the right one.
	argWrites := argumentWriteTargetsInRoot(clause, root)
	written := make(map[string]bool, len(argWrites.targets))
	for _, w := range argWrites.targets {
		written[w] = true
	}
	// touched also holds what the command deletes; see the expanded-target
	// check in the operand loop.
	touched := make(map[string]bool, len(written)+len(argWrites.deletes))
	for w := range written {
		touched[w] = true
	}
	for _, w := range argWrites.deletes {
		touched[w] = true
	}
	if command == "git" {
		for _, sib := range argWrites.siblings {
			if sameWorktreePath(sib.root, effectiveGitRoot) {
				for _, w := range sib.writes.targets {
					written[w] = true
				}
			}
		}
	}

	operandRoot := root
	if command == "git" {
		operandRoot = effectiveGitRoot
	}

	// The program a search or text tool runs (`grep 'a:.*'`, `sed 's/:.*//'`,
	// `jq .env`) is not a file it reads; its other operands and option values
	// are. See programOperandsOf.
	program := programOperands{}
	if !framing {
		program = programOperandsOf(command, words, at)
	}
	unbound := unknownReason
	for _, value := range program.attached {
		if reason, unv := secretOperandReason(value, operandRoot, limit); reason != "" {
			if !unv {
				return fmt.Sprintf("`%s` names %s", command, reason), false
			}
			if unbound == "" {
				unbound = fmt.Sprintf("`%s` names %s", command, reason)
			}
		}
	}

	for i := 0; i < len(words); i++ {
		if limit.Up(slowWords) {
			break
		}
		text := words[i].text
		if target, isRedirect := redirectionPrefix(text); isRedirect {
			// The operand of the operator is the next word when the operator
			// stands alone, else the rest of this one.
			operand := ""
			stripped := strings.TrimLeft(text, "0123456789&<>|")
			switch {
			case stripped != "":
				operand = stripped
			case target && i+1 < len(words):
				operand = words[i+1].text
				i++
			}
			if strings.Contains(text, "<") && !strings.Contains(text, "<<") && operand != "" {
				// words[i] is the operand's word: the operator's own when the
				// operand is attached, else the one just stepped onto.
				if unbound == "" && unboundOperand(words[i]) {
					unbound = fmt.Sprintf("an input redirection names an operand (`%s`) holding an expansion the gate "+
						"cannot resolve to a value, so the file it reads was not judged. Spell the operand out.", operand)
				}
				if reason, unv := secretOperandReason(operand, root, limit); reason != "" {
					if !unv {
						return fmt.Sprintf("an input redirection names %s", reason), false
					}
					if words[i].bareExpands && unbound == "" {
						unbound = fmt.Sprintf("an input redirection names %s", reason)
					}
				}
			}
			continue
		}
		// Every word after the command word as written is judged, whatever
		// program it is handed to: the reader only classifies the command.
		if framing || at < 0 || i <= judgedFrom {
			continue
		}
		// A write or delete target the shell expands (`rm .e*`, `cp x $X`,
		// `dd of=.e*`) is matched against the credentials it can expand to,
		// whatever the command: the write rungs take a glob as the literal path
		// it spells, and an unbound one as no path at all.
		if words[i].bareExpands {
			candidates := []string{text}
			if _, value, ok := strings.Cut(text, "="); ok {
				candidates = append(candidates, value)
			}
			for _, c := range candidates {
				if !touched[c] {
					continue
				}
				if reason, unv := secretOperandReason(c, operandRoot, limit); reason != "" {
					if !unv {
						return fmt.Sprintf("`%s` names %s", command, reason), false
					}
					if unbound == "" {
						unbound = fmt.Sprintf("`%s` names %s", command, reason)
					}
				}
				// One that can steer the path (an expansion beside "..") is the
				// write rungs' outside-root refusal, not an unreadable one.
				if unbound == "" && unboundOperand(words[i]) && !escapingPathWord(words[i], false) {
					unbound = fmt.Sprintf("`%s` writes through an operand (`%s`) holding an expansion the gate cannot "+
						"resolve to a value, so the file it changes was not judged. Spell the operand out.", command, text)
				}
			}
		}
		reads := !nonReadingCommands[command]
		if command == "git" {
			reads = gitContentSubcommands[gitSub]
		}
		if !reads {
			continue
		}
		if program.exempt[i] {
			if program.literal[i] {
				if reason, unv := secretOperandReasonLiteral(text, operandRoot, limit); reason != "" {
					if !unv {
						return fmt.Sprintf("`%s` names %s", command, reason), false
					}
					if unbound == "" {
						unbound = fmt.Sprintf("`%s` names %s", command, reason)
					}
				}
			}
			continue
		}
		if strings.HasPrefix(text, "-") && !strings.Contains(text, "=") && !words[i].bareExpands {
			continue
		}
		if unbound == "" && !written[text] && operandFromFile(command, words[i]) {
			unbound = fmt.Sprintf("`%s` has an operand (`%s`) holding an expansion the gate cannot resolve to a "+
				"value (a variable nothing binds, a parameter operator or a brace expansion), so the file it "+
				"names was not judged. Spell the operand out.", command, text)
		}
		operands := []string{text}
		if _, value, ok := strings.Cut(text, "="); ok {
			// `--file=.env`, `if=.env`: the value is the operand.
			operands = append(operands, value)
		}
		for _, operand := range operands {
			if operand == "" || written[operand] {
				continue
			}
			if carriesSubstitution(operand) {
				if fileReaders[command] {
					return fmt.Sprintf("`%s` has an operand (`%s`) that a command substitution chooses, so "+
						"the file it reads cannot be judged.", command, text), false
				}
				continue
			}
			if reason, unv := secretOperandReason(operand, operandRoot, limit); reason != "" {
				if !unv {
					return fmt.Sprintf("`%s` names %s", command, reason), false
				}
				if words[i].bareExpands && unbound == "" {
					unbound = fmt.Sprintf("`%s` names %s", command, reason)
				}
			}
		}
	}
	return unbound, unbound != ""
}

// operandFromFile reports whether w is an operand of command that sh expands
// to a value the gate cannot name, for a command whose operands are files it
// reads. A file reader (cat, head, cp …) is refused on any such expansion,
// including a plain unbound variable: its operand is the file and nothing else.
// Every other reading program, and git, keep the owner's 2026-10-24 decision to
// judge a bare unbound variable by its spelling and refuse only the computed
// forms (computedOperand). Programs that are neither — a harness command, eval,
// an unmodelled tool — have their own rungs and are not asked here.
func operandFromFile(command string, w shellWord) bool {
	if fileReaders[command] {
		return unboundOperand(w)
	}
	return computedOperand(w)
}

// readerBehindWrapper classifies the command a wrapper runs. It moves the
// command word past the program wrappers (commandWrappers, the one list the
// harness-only rung reads) to the reading program they run: `nice -n 5 cat $zz`
// hands $zz to cat. A wrapper's own options have an arity the gate does not
// know, so the reader is the first later word that names one; with none, the
// wrapper stays the command word.
//
// reader only CLASSIFIES the command. judgedFrom is the index of the command
// word as written (the first wrapper when argumentCommandWord stopped at a
// wrapper followed by an option, -1 when there is none) and bounds which words
// are judged: every word after it, including the ones between a wrapper and the
// reader (`nice awk 1 .env cat`, `xargs -a .env cat`).
func readerBehindWrapper(words []shellWord, at int) (reader, judgedFrom int) {
	judgedFrom = at
	start := at
	if start < 0 {
		for i, w := range words {
			if !w.quotedHead && commandWrappers[wrapperName(w.text)] {
				start = i
				judgedFrom = i
				break
			}
		}
		if start < 0 {
			return at, at
		}
	}
	for start < len(words) && !words[start].quotedHead && commandWrappers[wrapperName(words[start].text)] {
		next := -1
		for j := start + 1; j < len(words); j++ {
			name := wrapperName(words[j].text)
			if fileReaders[name] || readsOnlyCommands[name] || isGitWord(words[j].text) || commandWrappers[name] {
				next = j
				break
			}
		}
		if next < 0 {
			return at, judgedFrom
		}
		start = next
	}
	return start, judgedFrom
}

func wrapperName(word string) string {
	return strings.TrimSuffix(strings.ToLower(path.Base(word)), ".exe")
}

// gitSubcommand is the first non-option word after `git`, stepping over the
// global options that take a value.
func gitSubcommand(words []shellWord) string {
	if at := gitSubcommandAt(words); at >= 0 {
		return words[at].text
	}
	return ""
}

// secretOperandReason judges one operand, and each piece of a `rev:path` around
// the colon. It returns the clause for the refusal, and whether that refusal is
// unverifiable (e.g., an unexpandable or oversized wildcard) rather than a
// confirmed credential match.
func secretOperandReason(operand, root string, limit *LineTime) (string, bool) {
	return secretOperandReasonMode(operand, root, true, limit)
}

// secretOperandReasonLiteral is secretOperandReason without wildcard
// expansion: the operand is judged as the path it spells. It is for a word
// that is a program unless options from outside the command line say
// otherwise, where `.*` is a regex but `.env.local` may be a file.
func secretOperandReasonLiteral(operand, root string, limit *LineTime) (string, bool) {
	return secretOperandReasonMode(operand, root, false, limit)
}

func secretOperandReasonMode(operand, root string, expandGlobs bool, limit *LineTime) (string, bool) {
	candidates := []string{operand}
	if strings.Contains(operand, ":") {
		candidates = append(candidates, strings.Split(operand, ":")...)
	}
	unverifiableReason := ""
	for i, candidate := range candidates {
		// candidates[0] is the whole operand, so a piece's neighbour is one only
		// from the second piece on.
		if i > 1 && followsWebScheme(candidates[i-1], candidate) {
			if SecretPathSpelling(candidate) {
				return fmt.Sprintf("a path that holds credentials (`%s`), whose contents would enter the "+
					"model's context. Read access to credential files is refused for the shell as it is for "+
					"devcouncil_read_file.", candidate), false
			}
			continue
		}
		candidate = strings.TrimLeft(candidate, "!^")
		if candidate == "" {
			continue
		}
		class := classifyReadOperand(root, candidate, limit)
		if class == ReadSecretPath {
			return fmt.Sprintf("a path that holds credentials (`%s`), whose contents would enter the "+
				"model's context. Read access to credential files is refused for the shell as it is for "+
				"devcouncil_read_file.", candidate), false
		}
		if class == ReadOutsideRoot {
			candPath := filepath.FromSlash(normalizeSlashes(candidate))
			if root != "" && !filepath.IsAbs(candPath) {
				candPath = filepath.Join(root, candPath)
			}
			if SecretPathSpelling(candidate) || isOutsideCredentialTarget(candPath) {
				return fmt.Sprintf("a path that holds credentials (`%s`), whose contents would enter the "+
					"model's context. Read access to credential files is refused for the shell as it is for "+
					"devcouncil_read_file.", candidate), false
			}
		}
		if expandGlobs && root != "" && strings.ContainsAny(candidate, "*?[") {
			matched, unverifiable := globMatchesSecret(root, candidate, limit)
			if matched != "" {
				return fmt.Sprintf("a wildcard (`%s`) that matches a path holding credentials (`%s`), "+
					"whose contents would enter the model's context.", candidate, matched), false
			}
			if unverifiable != "" && unverifiableReason == "" {
				unverifiableReason = fmt.Sprintf("a wildcard (`%s`) that could not be verified (%s), "+
					"so the files it reaches were not all checked against credential paths.", candidate, unverifiable)
			}
		}
	}
	if unverifiableReason != "" {
		return unverifiableReason, true
	}
	return "", false
}

// followsWebScheme reports whether piece is the rest of an http or https
// address split at its first colon: before ends in the scheme, and piece is the
// `//host/path` after it.
//
// Such a piece is judged by its text and never looked up. It names no file, and
// on Windows it spells a network share, so a lookup connects to the host the
// command names and waits for it. Only these two schemes count: `file://` does
// name a file, and `rev:path` and `host:path` have readings that do.
func followsWebScheme(before, piece string) bool {
	if !strings.HasPrefix(piece, "//") {
		return false
	}
	before = strings.ToLower(before)
	// The scheme is what follows the last character a scheme cannot hold, so
	// `--url=https` ends in one and `xhttps` does not.
	start := strings.LastIndexFunc(before, func(r rune) bool {
		return (r < 'a' || r > 'z') && (r < '0' || r > '9') && !strings.ContainsRune("+-.", r)
	})
	scheme := before[start+1:]
	return scheme == "http" || scheme == "https"
}

func isOutsideCredentialTarget(candPath string) bool {
	slashed := filepath.ToSlash(candPath)
	if SecretPathSpelling(slashed) || SecretPathSpelling(path.Clean(slashed)) {
		return true
	}
	resolved, err := safefile.ResolvePath(candPath)
	if err != nil {
		return false
	}
	resolvedSlash := filepath.ToSlash(resolved)
	return SecretPathSpelling(resolvedSlash) || SecretPathSpelling(path.Clean(resolvedSlash))
}

// translatePOSIXGlob converts POSIX `[!...]` bracket negation to Go's `[^...]`
// and refuses POSIX bracket classes (`[:...:]`, `[....]`, `[=...=]`) or
// unclosed brackets that filepath.Glob does not expand the way a POSIX shell does.
func translatePOSIXGlob(pattern string) (string, string) {
	var b strings.Builder
	b.Grow(len(pattern))
	for i := 0; i < len(pattern); i++ {
		ch := pattern[i]
		if ch == '\\' && i+1 < len(pattern) {
			b.WriteByte(ch)
			i++
			b.WriteByte(pattern[i])
			continue
		}
		if ch != '[' {
			b.WriteByte(ch)
			continue
		}
		b.WriteByte('[')
		j := i + 1
		if j < len(pattern) && (pattern[j] == '!' || pattern[j] == '^') {
			b.WriteByte('^')
			j++
		}
		if j < len(pattern) && pattern[j] == ']' {
			b.WriteByte(']')
			j++
		}
		closed := false
		for ; j < len(pattern); j++ {
			if pattern[j] == '\\' && j+1 < len(pattern) {
				b.WriteByte(pattern[j])
				j++
				b.WriteByte(pattern[j])
				continue
			}
			if pattern[j] == '[' && j+1 < len(pattern) &&
				(pattern[j+1] == ':' || pattern[j+1] == '.' || pattern[j+1] == '=') {
				return "", "uses a POSIX bracket class that the gate cannot expand"
			}
			b.WriteByte(pattern[j])
			if pattern[j] == ']' {
				closed = true
				break
			}
		}
		if !closed {
			return "", "has an unclosed bracket expression"
		}
		i = j
	}
	return b.String(), ""
}

// globWithin is filepath.Glob for a pattern over many directories, which asks up
// before it reads the next one and stops, with what it has, when it is.
func globWithin(pattern string, up func() bool) ([]string, error) {
	if _, err := filepath.Match(pattern, ""); err != nil {
		return nil, err
	}
	dir, file := filepath.Split(pattern)
	if !strings.ContainsAny(dir[len(filepath.VolumeName(dir)):], "*?[") {
		return filepath.Glob(pattern)
	}
	dirs, err := globWithin(dir[:len(dir)-1], up)
	if err != nil {
		return nil, err
	}
	var matches []string
	for _, dir := range dirs {
		if up() {
			break
		}
		// ReadDir sorts. What cannot be read has no matches, as in Glob.
		entries, _ := os.ReadDir(dir)
		for _, entry := range entries {
			matched, err := filepath.Match(file, entry.Name())
			if err != nil {
				return nil, err
			}
			if matched {
				matches = append(matches, filepath.Join(dir, entry.Name()))
			}
		}
	}
	return matches, nil
}

// globMatchesSecret expands a wildcard operand against the tree (or outside
// root when prefixed with `..` or an absolute path) and returns the first match
// that holds credentials. When the pattern cannot be expanded or expands to
// more than maxGlobMatchesJudged entries without finding a credential in the
// judged prefix, it returns an unverifiable reason so the caller fails closed.
func globMatchesSecret(root, pattern string, limit *LineTime) (matched string, unverifiable string) {
	translated, reason := translatePOSIXGlob(normalizeSlashes(pattern))
	if reason != "" {
		return "", reason
	}
	globPat := filepath.FromSlash(translated)
	if !filepath.IsAbs(globPat) {
		globPat = filepath.Join(root, globPat)
	}
	matches, err := globWithin(globPat, func() bool { return limit.Up(slowPattern(pattern)) })
	if err != nil {
		return "", "wildcard could not be expanded: " + err.Error()
	}
	exceeded := len(matches) > maxGlobMatchesJudged
	if exceeded {
		matches = matches[:maxGlobMatchesJudged]
	}
	for _, m := range matches {
		if limit.Up(slowPattern(pattern)) {
			break
		}
		if _, statErr := os.Lstat(m); statErr != nil {
			continue
		}
		if rel, err := filepath.Rel(root, m); err == nil {
			relSlash := filepath.ToSlash(rel)
			if classifyRead(root, relSlash, limit) == ReadSecretPath {
				return relSlash, ""
			}
		}
		if isOutsideCredentialTarget(m) {
			return filepath.ToSlash(m), ""
		}
	}
	if exceeded {
		return "", fmt.Sprintf("wildcard expanded to more than %d matches", maxGlobMatchesJudged)
	}
	return "", ""
}
