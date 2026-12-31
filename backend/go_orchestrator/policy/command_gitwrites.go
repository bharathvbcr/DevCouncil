package policy

import "strings"

// gitWrites reads the git subcommands that change working-tree files named on
// their command line: checkout and restore overwrite them, rm and clean delete
// them, mv moves them. `git apply` changes files named inside a patch, which is
// the unjudged case.
//
// `git checkout` takes either a branch or paths, and without `--` the words do
// not say which. A word after the first is judged as a path only when its
// spelling is one the hard rules refuse; judging every word as a write would
// refuse `git checkout main` for a task whose scope does not list "main".
func gitWrites(args []shellWord) argWrites {
	at := gitSubcommandAt(args)
	if at < 0 {
		return argWrites{}
	}
	sub, rest := args[at].text, args[at+1:]
	switch sub {
	case "apply":
		return argWrites{unjudged: gitApplyUnjudged(args)}
	case "checkout":
		return gitCheckoutWrites(rest)
	case "restore":
		return gitRestoreWrites(rest)
	case "rm":
		p := parseGitOptArgs(rest, gitRmSpec)
		if p.has("--cached", "-n", "--dry-run") {
			return argWrites{}
		}
		w := literalDeletes(p.operands)
		if p.hasOrAmbiguous("--pathspec-from-file") {
			w.unjudged = "`git rm --pathspec-from-file` takes its paths from a file"
		}
		return w
	case "mv":
		return copyWrites(rest, true)
	case "clean":
		p := parseOptArgs(rest, "e", "exclude")
		if p.has("-n", "--dry-run") {
			return argWrites{}
		}
		if len(p.operands) == 0 {
			return argWrites{unjudged: "`git clean` removes every untracked file under the working directory"}
		}
		return literalDeletes(p.operands)
	}
	return argWrites{}
}

// siblingGitReadOnly are the git subcommands that only read: none of them
// changes a file, the index, or a ref of the worktree it is run in.
var siblingGitReadOnly = map[string]bool{
	"status": true, "diff": true, "log": true, "show": true, "whatchanged": true,
	"rev-parse": true, "rev-list": true, "merge-base": true, "ls-files": true,
	"ls-tree": true, "cat-file": true, "blame": true, "describe": true,
	"for-each-ref": true, "show-ref": true, "shortlog": true,
	// `fetch` updates remote-tracking refs, never the working tree or a local branch.
	"fetch": true,
	// `add` and `commit` record into the index and the current branch; neither
	// rewrites or discards a file in the working tree. `commit --amend` rewrites
	// a commit and is refused below.
	"add": true, "commit": true,
}

// siblingGitUnjudged says why a git command run in ANOTHER session's registered
// worktree (`git -C <sibling> ...`) may not run, or "" when it may.
//
// A write there is the other session's work. The modelled writes (checkout,
// restore, rm, mv, clean) name files the sibling evaluator can judge against the
// hard rules, but the hard rules are all it checks: it knows nothing of the
// sibling's plan or its lease holder, so a modelled `checkout -- .` would
// discard another session's edits and still pass. And no write rule models
// `reset`, `stash`, `switch`, `merge`, `rebase`, `pull`, `am`, `read-tree`,
// `update-ref`, `branch -D` or `worktree remove`, so a deny-list could not be
// complete. The rule is therefore a closed allowlist: git may look at a sibling
// and record into it, and everything else is refused with the reason below.
// Dry runs and listings are looked at, not run.
func siblingGitUnjudged(args []shellWord) string {
	at := gitSubcommandAt(args)
	if at < 0 {
		return ""
	}
	sub, rest := args[at].text, args[at+1:]
	switch sub {
	case "commit":
		p := parseGitOptArgs(rest, gitCommitSpec)
		if p.hasOrAmbiguous("--amend") {
			return siblingGitRefusal(sub+" --amend", "rewrites a commit")
		}
		return ""
	case "branch":
		p := parseOptArgs(rest, "", "contains", "no-contains", "merged", "no-merged", "points-at", "format", "sort", "color", "column", "abbrev")
		if p.has("-d", "-D", "--delete", "-m", "-M", "--move", "-c", "-C", "--copy", "-f", "--force",
			"-u", "--set-upstream-to", "--unset-upstream", "--edit-description", "--track", "-t", "--no-track") {
			return siblingGitRefusal("branch", "creates, moves or deletes a branch")
		}
		if len(p.operands) > 0 && !p.has("-l", "--list", "--contains", "--no-contains", "--merged", "--no-merged", "--points-at") {
			return siblingGitRefusal("branch", "creates a branch")
		}
		return ""
	case "worktree":
		if gitReadOnlyForm(sub, rest) {
			return ""
		}
		return siblingGitRefusal("worktree", "adds, moves or removes a worktree")
	case "stash":
		if first := firstOperand(rest); first == "list" || first == "show" {
			return ""
		}
		return siblingGitRefusal("stash", "moves another session's uncommitted work out of its working tree")
	case "apply":
		if gitApplyUnjudged(args) == "" {
			return ""
		}
		return siblingGitRefusal("apply", "changes the files named inside the patch")
	}
	if siblingGitReadOnly[sub] {
		return ""
	}
	return siblingGitRefusal(sub, "can rewrite or discard files, the index or refs in that worktree")
}

// firstOperand is the first word of a git subcommand's arguments that is not an
// option, or "".
func firstOperand(words []shellWord) string {
	for _, w := range words {
		if !strings.HasPrefix(w.text, "-") {
			return w.text
		}
	}
	return ""
}

func siblingGitRefusal(sub, why string) string {
	return "`git " + sub + "` " + why + " in another session's worktree; there git may only read " +
		"(status, diff, log, show, rev-parse, ls-files, blame, a branch or worktree or stash listing, " +
		"`apply --check`) or record (add, commit, fetch)"
}

// gitSubcommandAt is the index of the subcommand among the words after `git`,
// stepping over global options and unquoted redirections, or -1.
func gitSubcommandAt(words []shellWord) int {
	for i := 0; i < len(words); {
		w := words[i]
		if !w.quotedHead {
			if targetNext, isRedirect := redirectionPrefix(w.text); isRedirect {
				i++
				if targetNext && i < len(words) {
					i++
				}
				continue
			}
		}
		if w.text == "--" || w.text == "-" || !strings.HasPrefix(w.text, "-") {
			return i
		}
		_, _, _, next := stepGitGlobalOption(words, i)
		i = next
	}
	return -1
}

// gitSubcommandSpec describes a git subcommand's option catalog for
// prefix-matching long options according to git's parse-options rules.
type gitSubcommandSpec struct {
	shortValue string   // short option letters that take a value
	longFlags  []string // known boolean / optional-value long option names (without "--")
	longValues []string // known valued long option names taking the next word (without "--")
}

// resolveLong resolves a raw long option name (without "--" or "=value")
// against the catalog. Exact matches win; otherwise a unique prefix match
// returns its canonical name and arity. Multiple prefix matches return the
// candidate names in ambiguous so callers can fail closed without normalizing
// to a single flag.
func (s gitSubcommandSpec) resolveLong(raw string) (canonical string, arity int, ambiguous []string) {
	if raw == "" {
		return "", 0, nil
	}
	for _, name := range s.longValues {
		if name == raw {
			return name, 1, nil
		}
	}
	for _, name := range s.longFlags {
		if name == raw {
			return name, 0, nil
		}
	}
	var matches []string
	var matchedArity int
	for _, name := range s.longValues {
		if strings.HasPrefix(name, raw) {
			matches = append(matches, name)
			matchedArity = 1
		}
	}
	for _, name := range s.longFlags {
		if strings.HasPrefix(name, raw) {
			matches = append(matches, name)
			if len(matches) == 1 {
				matchedArity = 0
			}
		}
	}
	if len(matches) == 1 {
		return matches[0], matchedArity, nil
	}
	if len(matches) > 1 {
		return "", 0, matches
	}
	return "", 0, nil
}

// gitOptArgs is optArgs extended with git-specific metadata: ambiguous long
// option prefixes and the operand index where "--" appeared (-1 if absent).
type gitOptArgs struct {
	optArgs
	ambiguous map[string][]string // raw "--prefix" -> candidate canonical "--name"s
	dashdash  int
}

func (o gitOptArgs) hasAmbiguous(names ...string) bool {
	for _, candidates := range o.ambiguous {
		for _, c := range candidates {
			for _, n := range names {
				if c == n {
					return true
				}
			}
		}
	}
	return false
}

func (o gitOptArgs) hasOrAmbiguous(names ...string) bool {
	return o.has(names...) || o.hasAmbiguous(names...)
}

// parseGitOptArgs parses args for a git subcommand using spec, normalizing
// unambiguous long-option prefixes to their canonical "--name" before storing
// keys in optArgs and before skipping option values.
func parseGitOptArgs(args []shellWord, spec gitSubcommandSpec) gitOptArgs {
	out := gitOptArgs{
		optArgs:  optArgs{opts: map[string]string{}, all: map[string][]string{}},
		dashdash: -1,
	}
	record := func(name string, at, valueAt int, value string) {
		out.opts[name] = value
		out.all[name] = append(out.all[name], value)
		out.seen = append(out.seen, optOccurrence{name: name, at: at, valueAt: valueAt, value: value})
	}
	endOfOptions := false
	for k := 0; k < len(args); k++ {
		w := args[k].text
		if endOfOptions || w == "-" || !strings.HasPrefix(w, "-") {
			out.operands = append(out.operands, w)
			out.operandAt = append(out.operandAt, k)
			continue
		}
		if w == "--" {
			endOfOptions = true
			out.dashdash = len(out.operands)
			continue
		}
		if long, ok := strings.CutPrefix(w, "--"); ok {
			at := k
			rawName, value, hasValue := strings.Cut(long, "=")
			canonical, arity, ambig := spec.resolveLong(rawName)
			name := rawName
			if canonical != "" {
				name = canonical
			} else if len(ambig) > 0 {
				if out.ambiguous == nil {
					out.ambiguous = map[string][]string{}
				}
				prefixed := make([]string, len(ambig))
				for i, c := range ambig {
					prefixed[i] = "--" + c
				}
				out.ambiguous["--"+rawName] = prefixed
			}
			valueAt := -1
			if hasValue {
				valueAt = at
			} else if arity > 0 {
				if k+arity >= len(args) {
					out.missing = true
					k = len(args) - 1
				} else {
					k += arity
					valueAt = k
					value = args[k].text
				}
			}
			record("--"+name, at, valueAt, value)
			continue
		}
		cluster := w[1:]
		for c := 0; c < len(cluster); c++ {
			name := "-" + string(cluster[c])
			if strings.IndexByte(spec.shortValue, cluster[c]) < 0 {
				record(name, k, -1, "")
				continue
			}
			at, valueAt := k, k
			value := cluster[c+1:]
			if value == "" {
				if k+1 >= len(args) {
					out.missing = true
					valueAt = -1
				} else {
					k++
					valueAt = k
					value = args[k].text
				}
			}
			record(name, at, valueAt, value)
			break
		}
	}
	return out
}

var (
	gitRmSpec = gitSubcommandSpec{
		longFlags:  []string{"dry-run", "quiet", "cached", "force", "ignore-unmatch", "sparse", "pathspec-file-nul"},
		longValues: []string{"pathspec-from-file"},
	}
	gitCheckoutSpec = gitSubcommandSpec{
		shortValue: "bBU",
		longFlags: []string{
			"guess", "overlay", "auto-advance", "quiet", "recurse-submodules", "progress",
			"merge", "detach", "track", "force", "overwrite-ignore", "ignore-other-worktrees",
			"ours", "theirs", "patch", "ignore-skip-worktree-bits", "pathspec-file-nul",
		},
		longValues: []string{"conflict", "orphan", "unified", "inter-hunk-context", "pathspec-from-file"},
	}
	gitRestoreSpec = gitSubcommandSpec{
		shortValue: "sU",
		longFlags: []string{
			"staged", "worktree", "ignore-unmerged", "overlay", "quiet", "recurse-submodules",
			"progress", "merge", "ours", "theirs", "patch", "ignore-skip-worktree-bits",
			"pathspec-file-nul",
		},
		longValues: []string{"source", "conflict", "unmerged", "unified", "inter-hunk-context", "pathspec-from-file"},
	}
	gitCommitSpec = gitSubcommandSpec{
		shortValue: "mCcFtU",
		longFlags: []string{
			"quiet", "verbose", "reset-author", "signoff", "edit", "status", "gpg-sign",
			"all", "include", "interactive", "patch", "only", "no-verify", "verify",
			"dry-run", "short", "branch", "ahead-behind", "porcelain", "long", "null",
			"amend", "no-post-rewrite", "post-rewrite", "untracked-files", "pathspec-file-nul",
			"allow-empty", "allow-empty-message", "no-edit", "no-status", "no-gpg-sign",
		},
		longValues: []string{
			"message", "file", "author", "date", "reuse-message", "reedit-message",
			"fixup", "squash", "template", "cleanup", "trailer", "unified",
			"inter-hunk-context", "pathspec-from-file",
		},
	}
)

func gitCheckoutWrites(args []shellWord) argWrites {
	p := parseGitOptArgs(args, gitCheckoutSpec)
	if p.hasOrAmbiguous("--pathspec-from-file") {
		return argWrites{unjudged: "`git checkout --pathspec-from-file` takes its paths from a file"}
	}
	if p.has("-b", "-B", "--orphan") {
		return argWrites{} // creates a branch; what follows is a start point
	}
	if p.dashdash >= 0 {
		return literalWrites(p.operands[p.dashdash:])
	}
	// No `--`: the first word may be a tree-ish and the rest can only be
	// paths, but a lone word is a branch or a path and the line does not say.
	// A word is judged when it is not the first, or when its spelling is one
	// the hard rules refuse whichever it is.
	var written []string
	for i, word := range p.operands {
		if i > 0 || protectedSpelling(word) {
			written = append(written, word)
		}
	}
	return literalWrites(written)
}

func gitRestoreWrites(args []shellWord) argWrites {
	p := parseGitOptArgs(args, gitRestoreSpec)
	if p.hasOrAmbiguous("--pathspec-from-file") {
		return argWrites{unjudged: "`git restore --pathspec-from-file` takes its paths from a file"}
	}
	// --staged alone restores the index, not the working tree.
	if p.has("-S", "--staged") && !p.hasOrAmbiguous("-W", "--worktree") {
		return argWrites{}
	}
	return literalWrites(p.operands)
}

// protectedSpelling reports whether a word, read as a repository path by its
// text alone, is one the hard rules refuse to let anything write: a credential
// path, a protected repository path, or one outside the root.
func protectedSpelling(word string) bool {
	if word == "" || hasExpansion(word) {
		return false
	}
	if classifyReadOperand("", word, nil) != ReadAllowed {
		return true
	}
	cleaned := strings.TrimPrefix(normalizeSlashes(word), "./")
	return matchesRestricted(matcherOf(nil), cleaned) || IsPromptInput(cleaned)
}
