package policy

import (
	"slices"
	"strings"
)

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
		p := readGitArgs(rest, gitRmShape, "", "pathspec-from-file")
		if p.exempt("--cached", "") || p.exempt("--dry-run", "-n") {
			return argWrites{}
		}
		w := literalDeletes(p.plain.operands)
		if p.may("--pathspec-from-file") {
			w.unjudged = "`git rm --pathspec-from-file` takes its paths from a file"
		}
		return w
	case "mv":
		return copyWrites(rest, true)
	case "clean":
		p := readGitArgs(rest, gitCleanShape, "e", "exclude")
		if p.exempt("--dry-run", "-n") {
			return argWrites{}
		}
		if len(p.plain.operands) == 0 {
			return argWrites{unjudged: "`git clean` removes every untracked file under the working directory"}
		}
		return literalDeletes(p.plain.operands)
	}
	return argWrites{}
}

// gitArgs is the arguments of a git subcommand in two readings. plain knows
// options by their full names, and a few of those that take a value. full reads
// them as git does: `--workt` is `--worktree`, and what an option takes as its
// value is no option itself, so `--pathspec-from-f --cached` names a file.
//
// The operands are those of plain, which has the values it does not know among
// them. An option that lets a command off counts only when both readings have
// it in full, and one that makes it worse when either has it: so reading more
// of what git accepts adds refusals and takes none away.
type gitArgs struct{ plain, full optArgs }

func readGitArgs(args []shellWord, shape optShape, plainShort string, plainLong ...string) gitArgs {
	return gitArgs{parseOptArgs(args, plainShort, plainLong...), parseShaped(args, shape)}
}

// exempt reports whether the option is given, by its full name or its letter,
// and no `--no-…` behind it takes it back.
func (a gitArgs) exempt(long, short string) bool {
	return a.plain.has(long, short) && a.full.stands(long, short)
}

// may reports whether the long option is given, or anything short for it.
func (a gitArgs) may(long string) bool { return a.plain.has(long) || a.full.shortFor(long) }

// stands reports whether the last word on an option is that it is on.
func (o optArgs) stands(long, short string) bool {
	on := false
	for _, opt := range o.seen {
		if opt.name == long || opt.name == short {
			on = true
		} else if len(opt.name) > len("--no-") && strings.HasPrefix("--no-"+long[len("--"):], opt.name) {
			on = false
		}
	}
	return on
}

// shortFor reports whether an option is long or a beginning of it. Git refuses
// one that could be several options; which those are depends on its version, so
// it counts here.
func (o optArgs) shortFor(long string) bool {
	for name := range o.opts {
		if len(name) > len("--") && strings.HasPrefix(long, name) {
			return true
		}
	}
	return false
}

func gitShape(short, attached string, long ...string) optShape {
	shape := optShape{short: short, attached: attached, long: map[string]int{}, shortened: true}
	for _, name := range long {
		shape.long[name] = 1
	}
	return shape
}

// The options of git's subcommands that take a value (git 2.54).
var (
	gitRmShape       = gitShape("", "", "pathspec-from-file")
	gitCleanShape    = gitShape("e", "", "exclude")
	gitCheckoutShape = gitShape("bBU", "", "conflict", "orphan", "unified", "inter-hunk-context", "pathspec-from-file")
	gitRestoreShape  = gitShape("sU", "", "source", "conflict", "unified", "inter-hunk-context", "pathspec-from-file")
	gitCommitShape   = gitShape("mCcFtU", "Su", "message", "file", "author", "date", "reuse-message", "reedit-message", "fixup", "squash",
		"template", "cleanup", "trailer", "unified", "inter-hunk-context", "pathspec-from-file")
	gitBranchShape = gitShape("u", "", "contains", "no-contains", "merged", "no-merged", "points-at", "format", "sort", "set-upstream-to")
)

// createsBranch reports whether `git checkout` with these arguments makes a
// branch, so that what follows is a start point and no path.
func createsBranch(full optArgs) bool { return full.has("-b", "-B") || full.stands("--orphan", "") }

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
		p := readGitArgs(rest, gitCommitShape, "mCcF", "message", "file", "author", "date", "reuse-message", "reedit-message", "fixup", "squash", "template", "cleanup", "trailer")
		for _, reading := range []optArgs{p.plain, p.full} {
			for opt := range reading.opts {
				if len(opt) >= len("--am") && strings.HasPrefix("--amend", opt) {
					return siblingGitRefusal(sub+" --amend", "rewrites a commit")
				}
			}
		}
		return ""
	case "branch":
		p := readGitArgs(rest, gitBranchShape, "", "contains", "no-contains", "merged", "no-merged", "points-at", "format", "sort", "color", "column", "abbrev")
		changes := slices.ContainsFunc([]string{"--delete", "--move", "--copy", "--force", "--set-upstream-to", "--unset-upstream",
			"--edit-description", "--track", "--no-track"}, p.may)
		for _, reading := range []optArgs{p.plain, p.full} {
			if changes || reading.has("-d", "-D", "-m", "-M", "-c", "-C", "-f", "-u", "-t") {
				return siblingGitRefusal("branch", "creates, moves or deletes a branch")
			}
			if len(reading.operands) > 0 && !reading.has("-l", "--list", "--contains", "--no-contains", "--merged", "--no-merged", "--points-at") {
				return siblingGitRefusal("branch", "creates a branch")
			}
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

func gitCheckoutWrites(args []shellWord) argWrites {
	const fromFile = "`git checkout --pathspec-from-file` takes its paths from a file"
	full := parseShaped(args, gitCheckoutShape)
	creates := createsBranch(full)
	unjudged := ""
	if !creates && full.shortFor("--pathspec-from-file") {
		unjudged = fromFile
	}
	var words []string
	dashdash := -1
	for _, a := range args {
		text := a.text
		if text == "--" && dashdash < 0 {
			dashdash = len(words)
			continue
		}
		if dashdash < 0 && strings.HasPrefix(text, "-") && text != "-" {
			name, _, _ := strings.Cut(text, "=")
			switch name {
			case "-b", "-B", "--orphan":
				if creates {
					return argWrites{} // what follows is a start point
				}
			case "--pathspec-from-file":
				return argWrites{unjudged: fromFile}
			}
			continue
		}
		words = append(words, text)
	}
	if dashdash >= 0 {
		w := literalWrites(words[dashdash:])
		w.unjudged = unjudged
		return w
	}
	// No `--`: the first word may be a tree-ish and the rest can only be
	// paths, but a lone word is a branch or a path and the line does not say.
	// A word is judged when it is not the first, or when its spelling is one
	// the hard rules refuse whichever it is.
	var written []string
	for i, word := range words {
		if i > 0 || protectedSpelling(word) {
			written = append(written, word)
		}
	}
	w := literalWrites(written)
	w.unjudged = unjudged
	return w
}

func gitRestoreWrites(args []shellWord) argWrites {
	p := readGitArgs(args, gitRestoreShape, "s", "source", "pathspec-from-file", "conflict", "unmerged")
	var w argWrites
	if p.may("--pathspec-from-file") {
		w.unjudged = "`git restore --pathspec-from-file` takes its paths from a file"
	}
	// --staged alone restores the index, not the working tree. Git takes no paths
	// beside those of the file, and a shortened option may stand for another.
	index := p.exempt("--staged", "-S") && !p.plain.has("-W") && !p.full.has("-W") && !p.may("--worktree")
	if !index && !p.plain.has("--pathspec-from-file") {
		w.merge(literalWrites(p.plain.operands))
	}
	return w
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
