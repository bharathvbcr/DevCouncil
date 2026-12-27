package policy

import (
	"fmt"
	"strings"
)

// readOnlyGitSubcommands are the git subcommands whose purpose is to look. They
// are the ones a no-lease allowlist (`git status`, `git diff *`) or a task's
// `git log *` admits by their leading words alone, so what follows those words
// is the whole of what the command can do — and this rung is what reads it.
var readOnlyGitSubcommands = map[string]bool{
	"diff": true, "log": true, "show": true, "status": true, "whatchanged": true,
}

// allowedGitSubcommands is the closed allowlist of modelled git subcommands
// permitted under HardRules: true. Any git subcommand not in this set —
// including unmodelled plumbing commands (fast-export, diff-tree, diff-files,
// diff-index, reflog, stash, update-ref, config, am, etc.) and custom aliases —
// fails closed with RuleCommandGitReadArgument.
var allowedGitSubcommands = map[string]bool{
	// Read-only orientation and inspection.
	"status": true, "diff": true, "log": true, "show": true, "whatchanged": true,
	"branch": true, "rev-parse": true, "ls-files": true, "blame": true,
	"rev-list": true, "merge-base": true, "ls-tree": true, "cat-file": true,
	"grep": true, "annotate": true, "describe": true, "for-each-ref": true,
	"show-ref": true, "shortlog": true, "check-ignore": true, "version": true,
	// Standard editing, staging, commit, branch, and remote operations.
	"add": true, "commit": true, "checkout": true, "restore": true, "switch": true,
	"fetch": true, "push": true, "pull": true, "merge": true, "rebase": true,
	"rm": true, "mv": true, "clean": true, "apply": true,
	"reset": true, "cherry-pick": true, "revert": true, "tag": true, "remote": true,
}

// gitReadOnlyForm reports whether a git subcommand that is not on
// allowedGitSubcommands, because most of its forms write state no rule models
// (a worktree, a stash), is being run in one of its forms that only looks:
// `worktree list` and `worktree prune --dry-run`/`-n`, which print worktree paths,
// branches and heads and nothing of any file. Every other worktree form (add,
// move, remove, lock, unlock, repair, a real prune) stays refused by the
// allowlist. rest is the words after the subcommand. The sibling-worktree rung
// (siblingGitUnjudged) asks the same question for worktree, so the two cannot
// disagree about what a worktree listing is.
//
// stash has no read form here: `stash show -p`, `stash show --include-untracked`
// and `stash list -p` print the stashed content, which can be an untracked
// credential file (`stash -u` takes .env), and no path rule can judge what a
// stash holds. branch, tag and remote are allowlisted as whole subcommands, so
// their listings (`branch --list`, `tag -l`, `remote -v`) were never refused here.
func gitReadOnlyForm(sub string, rest []shellWord) bool {
	switch sub {
	case "worktree":
		switch firstOperand(rest) {
		case "list":
			return true
		case "prune":
			return gitDryRunRequested(rest)
		}
	}
	return false
}

// gitDryRunRequested reports whether words carry `--dry-run` or `-n`, alone or in a
// short-option cluster (`-vn`). An abbreviation of --dry-run is not recognised,
// so it is refused rather than guessed at.
func gitDryRunRequested(words []shellWord) bool {
	for _, w := range words {
		t := w.text
		if t == "--" {
			return false
		}
		if t == "--dry-run" {
			return true
		}
		if len(t) > 1 && t[0] == '-' && t[1] != '-' && !hasExpansion(t) && strings.ContainsRune(t[1:], 'n') {
			return true
		}
	}
	return false
}

// safeGitGlobalOptions are the global options a git invocation may carry:
// presentation, locking, and version query only. Every other one is refused, so
// an option git grows later is refused until someone decides it is safe. The
// ones that matter today are -c and --config-env (they set diff.external,
// core.pager, aliases), and --exec-path.
var safeGitGlobalOptions = map[string]bool{
	"--no-pager": true, "--no-optional-locks": true, "-P": true,
	"--no-replace-objects": true, "--literal-pathspecs": true,
	"--glob-pathspecs": true, "--noglob-pathspecs": true, "--icase-pathspecs": true,
	"--version": true, "-v": true,
}

// safeGitConfigKeys are the `-c` keys a read-only invocation may set: they
// change how output is laid out, never which program runs, which file is read
// or which tree is looked at. Matched case-insensitively, as git matches them.
// An `-c` naming any other key is refused, so a key git grows later is refused
// until someone decides it is safe — diff.external, core.sshCommand,
// core.fsmonitor and alias.* all run programs.
var safeGitConfigKeys = map[string]bool{
	"core.quotepath": true, "core.abbrev": true, "core.precomposeunicode": true,
	"log.decorate": true, "log.date": true, "log.abbrevcommit": true, "log.follow": true,
	"log.mailmap": true, "log.showroot": true,
	"diff.noprefix": true, "diff.mnemonicprefix": true, "diff.renames": true,
	"diff.relative": true, "diff.algorithm": true, "diff.colormoved": true,
	"diff.indentheuristic": true, "diff.context": true, "diff.interhunkcontext": true,
	"diff.statgraphwidth": true, "diff.suppressblankempty": true,
	"status.short": true, "status.branch": true, "status.showuntrackedfiles": true,
	"status.renames": true, "i18n.logoutputencoding": true,
}

// safeGitConfigPrefixes are the key families that only affect presentation.
var safeGitConfigPrefixes = []string{"color.", "advice.", "column."}

// safePagers are the pager values that page and nothing else. A pager is a
// program, so `core.pager=x` runs x; these are the ones agents use to turn
// paging off.
var safePagers = map[string]bool{
	"": true, "cat": true, "less": true, "more": true, "less -R": true,
	"less -FR": true, "less -FRX": true, "true": true, "false": true,
}

// safeGitConfig reports whether one `-c key=value` is safe on a git invocation.
// A key with no `=` is set to true, as git reads it.
func safeGitConfig(setting string) bool {
	if hasExpansion(setting) {
		return false
	}
	key, value, hasEq := strings.Cut(setting, "=")
	key = strings.ToLower(key)
	if key == "core.pager" || strings.HasPrefix(key, "pager.") {
		return safePagers[value]
	}
	// Skipping the repository's own hooks is allowed only when pointed at the
	// null device (/dev/null or NUL); any other value can point git at a
	// writable hook directory.
	if key == "core.hookspath" {
		return hasEq && isNullDevice(value)
	}
	// Disabling fsmonitor is safe; any other value names a program git runs.
	if key == "core.fsmonitor" {
		return hasEq && strings.EqualFold(value, "false")
	}
	if safeGitConfigKeys[key] {
		return true
	}
	for _, prefix := range safeGitConfigPrefixes {
		if strings.HasPrefix(key, prefix) {
			return true
		}
	}
	return false
}

// isNullDevice reports whether value names the platform null device (/dev/null
// on Unix or NUL on Windows).
func isNullDevice(value string) bool {
	return value == "/dev/null" || strings.EqualFold(value, "NUL")
}

// safeGitEnvironment reports whether a GIT_* assignment ahead of a git
// invocation only changes presentation, locking, or commit identity metadata,
// or points git at an index file inside the repository that is not a credential
// path.
func safeGitEnvironment(name, value, root string) bool {
	if hasExpansion(value) {
		return false
	}
	switch name {
	case "GIT_PAGER":
		return safePagers[value]
	case "GIT_INDEX_FILE":
		return value != "" && classifyReadOperand(root, value, nil) == ReadAllowed
	case "GIT_OPTIONAL_LOCKS", "GIT_TERMINAL_PROMPT", "GIT_CONFIG_NOSYSTEM", "GIT_FLUSH",
		"GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS",
		"GIT_ICASE_PATHSPECS", "GIT_NO_REPLACE_OBJECTS",
		"GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_AUTHOR_DATE",
		"GIT_COMMITTER_NAME", "GIT_COMMITTER_EMAIL", "GIT_COMMITTER_DATE":
		return true
	}
	return false
}

// gitUnsafeLongOptions are the long options of diff, log and show that write a
// file, read a file the repository does not hold, or run a program. A word
// refuses when it is a prefix of one of these: git (and argparse) accept any
// unambiguous abbreviation, so `--outp=x` writes x exactly as `--output=x`
// does, and an abbreviation that git would reject as ambiguous is refused too,
// which costs nothing because it would not run.
var gitUnsafeLongOptions = []struct{ name, why string }{
	{"--output", "writes the diff to a file"},
	{"--no-index", "compares files outside the repository, bypassing the path rules"},
	{"--ext-diff", "runs an external diff program"},
	{"--textconv", "runs the configured textconv programs"},
	{"--orderfile", "reads a file outside the path rules"},
}

// gitShortOptionsWithValue are the short options of diff, log and show whose
// value is the rest of the cluster (or the next word): `-pO../x` is -p and
// -O ../x, and the S in `-Sfoo` is a search string, not a flag.
const gitShortOptionsWithValue = "SGUMCBlLIOXn"

// readOnlyArgumentViolation reports why a clause that runs a read-only git
// subcommand does more than read the working tree, or "" when it does not.
//
// An allowlist entry like `git diff *` says which command may run; it says
// nothing about the arguments, and git's arguments reach well beyond "show me
// the change": --output writes a file, --no-index reads any two paths on disk
// (git also switches to it by itself when a path argument lies outside the
// repository), `-c diff.external=…` and GIT_EXTERNAL_DIFF run a program, and a
// pathspec or `rev:path` can name .env. None of that went through the file
// rules, which is what this rung is for: it reads the clause's own words —
// dequoted by shellWords, the splitter the rest of the ladder uses — and
// refuses anything that is not plain orientation. It fails closed: a word it
// cannot resolve to a literal (an expansion) is refused, not guessed at.
//
// root may be empty. With a root, paths are judged by ClassifyRead, which also
// follows symlinks; without one, by their text alone.
func readOnlyArgumentViolation(clause, root string, limit *LineTime) string {
	words := shellWords(clause)
	at := argumentCommandWord(words)
	if at < 0 || !isGitWord(words[at].text) {
		return ""
	}
	// Global options sit between `git` and the subcommand. Whether the
	// invocation is a read-only one is only known once the subcommand is found,
	// so the first unsafe global is remembered and reported then.
	effectiveRoot := root
	unsafeGlobal := ""
	i := at + 1
	for i < len(words) {
		if !words[i].quotedHead {
			if targetNext, isRedirect := redirectionPrefix(words[i].text); isRedirect {
				i++
				if targetNext && i < len(words) {
					i++
				}
				continue
			}
		}
		if words[i].text == "--" || words[i].text == "-" || !strings.HasPrefix(words[i].text, "-") {
			break
		}
		opt := words[i].text
		name, val, hasValue, next := stepGitGlobalOption(words, i)
		// Directory options (-C / --git-dir / --work-tree) keep their own refusal
		// in command.directory_change when they leave the registered worktree
		// family; when -C resolves to a registered sibling worktree, advance
		// effectiveRoot so read arguments are checked against that worktree.
		isDirectory := name == "-C" || name == "--git-dir" || name == "--work-tree"
		if name == "-C" && hasValue && effectiveRoot != "" {
			if nextRoot, ok := SameRegisteredWorktree(effectiveRoot, val); ok {
				effectiveRoot = nextRoot
			}
		}
		safe := safeGitGlobalOptions[name] && !hasValue
		if name == "-c" && hasValue {
			safe = safeGitConfig(val)
		}
		if !isDirectory && !safe {
			if unsafeGlobal == "" {
				unsafeGlobal = opt
			}
		}
		i = next
	}
	if i >= len(words) {
		if unsafeGlobal != "" {
			return fmt.Sprintf("`git` here runs with the global option `%s`, which can point git at "+
				"other configuration, programs or trees and is not allowed.", unsafeGlobal)
		}
		for _, w := range words[:at] {
			if name, value, ok := strings.Cut(w.text, "="); ok && strings.HasPrefix(name, "GIT_") && isAssignmentWord(w.text) &&
				!safeGitEnvironment(name, value, effectiveRoot) {
				return fmt.Sprintf("`git` here runs with %s set, which redirects git to other "+
					"programs, configuration or trees than the ones the gate judged.", name)
			}
		}
		return ""
	}
	sub := words[i].text
	readForm := !allowedGitSubcommands[sub] && gitReadOnlyForm(sub, words[i+1:])
	if !allowedGitSubcommands[sub] && !readForm {
		return fmt.Sprintf("`git %s` is not an allowlisted git subcommand: unmodelled plumbing commands "+
			"and aliases are refused under hard rules.", sub)
	}
	if unsafeGlobal != "" {
		return fmt.Sprintf("`git %s` here runs with the global option `%s`, which can point git at "+
			"other configuration, programs or trees and is not allowed.", sub, unsafeGlobal)
	}
	for _, w := range words[:at] {
		if name, value, ok := strings.Cut(w.text, "="); ok && strings.HasPrefix(name, "GIT_") && isAssignmentWord(w.text) &&
			!safeGitEnvironment(name, value, effectiveRoot) {
			return fmt.Sprintf("`git %s` here runs with %s set, which redirects git to other "+
				"programs, configuration or trees than the ones the gate judged.", sub, name)
		}
	}
	// A read form of a write-modelled subcommand gets the same argument checks
	// as diff/log/show, so an option git grows on it later is judged too.
	if !readOnlyGitSubcommands[sub] && !readForm {
		return ""
	}

	endOfOptions := false
	for idx := i + 1; idx < len(words); idx++ {
		w := words[idx]
		if !w.quotedHead {
			if targetNext, isRedirect := redirectionPrefix(w.text); isRedirect {
				if targetNext {
					idx++
				}
				continue
			}
		}
		text := w.text
		switch {
		case !endOfOptions && text == "--":
			endOfOptions = true
		case !endOfOptions && strings.HasPrefix(text, "--"):
			name, value, _ := strings.Cut(text, "=")
			if w.bareExpands && hasExpansion(value) {
				return fmt.Sprintf("`git %s` has an option value (`%s`) holding an unquoted expansion, which the "+
					"shell word-splits into words the gate cannot judge.", sub, text)
			}
			if hasExpansion(name) {
				return fmt.Sprintf("`git %s` has an option (`%s`) that only the shell can spell out, so the "+
					"gate cannot tell what it is.", sub, text)
			}
			for _, bad := range gitUnsafeLongOptions {
				if strings.HasPrefix(bad.name, name) {
					return fmt.Sprintf("`git %s %s` is refused: %s (%s).", sub, text, bad.why, bad.name)
				}
			}
		case !endOfOptions && len(text) > 1 && text[0] == '-':
			if hasExpansion(text[:2]) || (w.bareExpands && hasExpansion(text)) {
				return fmt.Sprintf("`git %s` has an option (`%s`) that only the shell can spell out.", sub, text)
			}
			for _, c := range text[1:] {
				if c == 'O' {
					return fmt.Sprintf("`git %s %s` is refused: -O reads an order file outside the path rules.", sub, text)
				}
				if strings.ContainsRune(gitShortOptionsWithValue, c) {
					break // the rest of the cluster is this option's value
				}
			}
		default:
			// A bare reference before ".." only counts where it can be a path:
			// after "--", or with a slash (HEAD:src/$d/../x); $a..$b is a range.
			if computedOperand(w) || (escapingPathWord(w, true) && (endOfOptions || strings.Contains(text, "/"))) {
				return fmt.Sprintf("`git %s %s` is refused: the operand holds an expansion the gate cannot "+
					"resolve to a value (a parameter operator, a special parameter, a brace expansion, or an expansion beside a parent-directory component), "+
					"so the path or revision it names was not judged. Spell the operand out.", sub, text)
			}
			if reason := readOnlyOperandViolation(text, effectiveRoot, limit); reason != "" {
				return fmt.Sprintf("`git %s %s` is refused: %s", sub, text, reason)
			}
		}
	}
	return ""
}

// hasExpansion reports whether a word carries a parameter expansion, a
// substitution or a leading tilde — text whose value only the shell knows.
// A tilde elsewhere is a revision suffix (`HEAD~1`), not an expansion.
func hasExpansion(word string) bool {
	return strings.ContainsAny(word, "$`") || strings.HasPrefix(word, "~")
}

// carriesSubstitution reports whether a word holds text only running a command
// can produce: a $( … ) or backtick span, or the placeholder the argument scan
// leaves where one was.
//
// It is the narrower question the operand rungs ask. A parameter expansion the
// line does not bind ($OUT, ${dir}) is no longer refused on sight (owner
// decision, 2026-10-24): expandBindings has already rewritten every variable
// the line or the well-known environment names, so what is left is a value
// the gate cannot know, and refusing every such operand blocked the loops and
// scratch variables agents write constantly. Such a word is judged by its
// literal text instead — `$X/.env` still names a credential file — and the
// cost, a parent environment pointing a variable somewhere the gate did not
// see, is the one the owner accepted. A substitution stays refused: it runs a
// command to choose the path, and that is not a value at all.
func carriesSubstitution(word string) bool {
	return strings.Contains(word, "$(") || strings.Contains(word, "`")
}

// readOnlyOperandViolation judges one non-option word of a read-only git
// command. It is a revision, a pathspec or `rev:path`, and the gate cannot tell
// which, so every reading of it is judged: the word itself, and each piece of
// it around ":" with any pathspec magic (`(top)`, `!`, `^`) removed. A revision
// that is also a plausible path (`origin/main`) is judged and passes, because a
// path inside the root that is not secret is readable.
func readOnlyOperandViolation(word, root string, limit *LineTime) string {
	if carriesSubstitution(word) {
		return "it carries a command substitution, so the path it names cannot be judged."
	}
	var pieces []string
	if !strings.ContainsRune(word, ':') {
		pieces = append(pieces, word)
	} else if SecretPathSpelling(word) {
		return "it names a path that holds credentials, whose contents would enter the model's context."
	}
	split := strings.Split(word, ":")
	for i, piece := range split {
		if i > 0 && followsWebScheme(split[i-1], piece) {
			// Outside by its text, which is what a lookup would say after
			// asking the host it names.
			return "it names a path outside the repository (git compares such a path as files on disk)."
		}
		piece = strings.TrimLeft(piece, "!^")
		if strings.HasPrefix(piece, "(") {
			if end := strings.IndexByte(piece, ')'); end >= 0 {
				piece = piece[end+1:]
			}
		}
		pieces = append(pieces, piece)
	}
	for _, piece := range pieces {
		if piece == "" {
			continue
		}
		if limit.Up(slowWords) {
			return ""
		}
		if class := classifyReadOperand(root, piece, limit); class == ReadOutsideRoot {
			return "it names a path outside the repository (git compares such a path as files on disk)."
		} else if class == ReadSecretPath {
			return "it names a path that holds credentials, whose contents would enter the model's context."
		}
	}
	return ""
}

// classifyReadOperand is ClassifyRead with a fallback for a gate that has no
// root: text alone decides, so an absolute path or a `..` component is outside
// and a credential name is secret.
func classifyReadOperand(root, operand string, limit *LineTime) ReadClass {
	if root != "" {
		return classifyRead(root, operand, limit)
	}
	slashed := normalizeSlashes(operand)
	if strings.HasPrefix(slashed, "/") || strings.HasPrefix(slashed, "\\") || strings.Contains(operand, `:\`) {
		return ReadOutsideRoot
	}
	for _, part := range strings.Split(slashed, "/") {
		if part == ".." {
			return ReadOutsideRoot
		}
	}
	if SecretPathSpelling(operand) {
		return ReadSecretPath
	}
	return ReadAllowed
}
