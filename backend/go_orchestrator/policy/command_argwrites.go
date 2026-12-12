package policy

import (
	"path"
	"strings"
)

// argumentWriteTargets returns the files the commands in line write through
// their arguments, whether any of those files could not be named, and — when
// the line has a command that writes files its text never names (git apply,
// patch with no file operand, xargs or find running a writer) — a reason a
// caller with a task scope bound must refuse it for. See command_filewrites.go.
//
// line is the masked text redirectTargets builds: substitutions, output
// redirections and subshell parentheses are already gone, so each clause is the
// command's own words. Clauses are split by SplitCommandChain and words by
// shellWords — the ladder's own splitters, not a second reading of the grammar.
//
// The commands are the ones that write a file named in their arguments as
// their ordinary purpose:
//
//   - sed with -i/-I/--in-place in any spelling writes every file operand, and
//     a backup beside each when a suffix is given. Without in-place it writes
//     nothing. The script (the first operand, unless -e/-f supplied it) is not
//     a file.
//   - tee writes every file operand.
//   - cp writes its destination — or DIR/basename(source) for each source when
//     the destination is a directory: named by -t/--target-directory, written
//     with a trailing slash, or implied by more than one source.
//   - mv writes the same paths as cp, and changes every source too: it removes
//     it.
//   - rm, truncate and touch write every file operand; install, ln and rsync
//     name their destination like cp; patch writes its file operand (or -o's
//     output); dd writes of=; perl -i rewrites its file operands like sed -i.
//   - pytest writes the report, temporary and cache locations its options name;
//     see pytestWrites.
//
// A destination given without a trailing slash is judged as the path written,
// even though an existing directory there would receive DIR/basename instead;
// the filesystem is not consulted. An operand only the shell can resolve
// reports opacity, as an unresolvable redirection target does. A glob is
// judged as the literal path, as a glob in a redirection target is.
func argumentWriteTargets(line string) argWrites {
	return argumentWriteTargetsInRoot(line, "")
}

func argumentWriteTargetsInRoot(line, root string) argWrites {
	var all argWrites
	for _, clause := range SplitCommandChain(line) {
		words := shellWords(clause)
		peel := peelCommand(words)
		all.merge(literalWrites(peel.writes))
		if peel.computed != "" && all.unjudged == "" {
			all.unjudged = "a wrapper runs a command the shell computes (`" + peel.computed + "`), so what it writes cannot be told"
		}
		if peel.reparse != "" {
			all.merge(argumentWriteTargetsInRoot(reparseLine(peel.reparse, peel.reparseRest), root))
			continue
		}
		at := peel.at
		if at < 0 {
			continue
		}
		var args []shellWord
		for k := at + 1; k < len(words); k++ {
			// Input redirections are still in the text (only output ones were
			// masked); `tee < in f` reads in and writes f.
			if !words[k].quotedHead {
				if operand, isRedirect := redirectionPrefix(words[k].text); isRedirect {
					if operand {
						k++
					}
					continue
				}
			}
			args = append(args, words[k])
		}
		cw := commandWrites(words, at, args, 0)
		cw.unjudgeable = unjudgeableTargets(args, cw)
		if root != "" && isGitWord(words[at].text) {
			if gitRoot, _, escaped := resolveGitClauseWorktree(words, at, root); !escaped && gitRoot != "" && !sameWorktreePath(gitRoot, root) {
				// Another session's worktree: git may read it and record into
				// it, and nothing else runs there (siblingGitUnjudged).
				if reason := siblingGitUnjudged(args); reason != "" {
					cw.unjudged = reason
				}
				all.mergeSibling(gitRoot, cw)
				continue
			}
		}
		all.merge(cw)
	}
	return all
}

// unjudgeableTargets returns the operand words (or the value of an `of=` /
// `--opt=` word) that a command writes through and whose expansion can steer
// the path (escapingPathWord). A word is one the command writes through when a
// target it was judged to write is that word, or is built from it (the
// DIR/basename of cp, the backup name of sed -i), so a source that is only read
// is not refused here.
func unjudgeableTargets(args []shellWord, cw argWrites) []string {
	if len(cw.targets) == 0 && len(cw.deletes) == 0 {
		return nil
	}
	builtFrom := func(candidate string) bool {
		dir := strings.TrimRight(candidate, "/") + "/"
		for _, set := range [][]string{cw.targets, cw.deletes} {
			for _, t := range set {
				if t == candidate || strings.HasPrefix(t, candidate) || strings.HasPrefix(t, dir) {
					return true
				}
			}
		}
		return false
	}
	var out []string
	for _, a := range args {
		candidates := []string{a.text}
		if _, value, ok := strings.Cut(a.text, "="); ok {
			candidates = append(candidates, value)
		}
		for _, c := range candidates {
			w := a
			w.text = c
			if c != "" && escapingPathWord(w, false) && builtFrom(c) {
				out = append(out, c)
				break
			}
		}
	}
	return out
}

// shellReservedPrefixes are the reserved words that may stand before a simple
// command in a clause the chain splitter produced: `if tee f; then …`,
// `then tee f`, `{ tee f; }`, `! tee f`.
var shellReservedPrefixes = map[string]bool{
	"if": true, "then": true, "else": true, "elif": true, "do": true,
	"while": true, "until": true, "!": true, "{": true,
}

// argumentCommandWord returns the index of the word sh would run in one
// clause, or -1. Assignments and redirections before it are stepped over as in
// reparsingCommandWord; so are reserved words and the wrappers of wrapperSpecs
// together with their own options (peelCommand). A wrapper option the table
// does not describe gives the guessed command word, never -1 for a clause that
// runs something.
func argumentCommandWord(words []shellWord) int {
	return peelCommand(words).at
}

// sedWrites reads a sed argument list the way GNU sed does — options may
// follow operands, and -i takes its suffix only attached — with one
// concession to BSD sed, where -i always takes a suffix: an empty word or one
// starting with "." after a bare -i is that suffix (macOS writes an empty
// quoted suffix to mean "no backup", and `sed -i .bak …` to keep one). No sed script begins with ".", and an empty script is no
// script, so neither reading can mistake a GNU script for it.
func sedWrites(args []shellWord) ([]string, bool) {
	inPlace, haveScript, endOfOptions := false, false, false
	suffix := ""
	var operands []string
	for k := 0; k < len(args); k++ {
		w := args[k].text
		if endOfOptions || w == "-" || !strings.HasPrefix(w, "-") {
			operands = append(operands, w)
			continue
		}
		if w == "--" {
			endOfOptions = true
			continue
		}
		if long, ok := strings.CutPrefix(w, "--"); ok {
			name, value, hasValue := strings.Cut(long, "=")
			switch name {
			case "in-place":
				inPlace = true
				if hasValue {
					suffix = value
				}
			case "expression", "file":
				haveScript = true
				if !hasValue {
					k++
				}
			case "line-length":
				if !hasValue {
					k++
				}
			}
			continue
		}
		cluster := w[1:]
		for c := 0; c < len(cluster); c++ {
			switch cluster[c] {
			case 'i', 'I':
				inPlace = true
				if rest := cluster[c+1:]; rest != "" {
					suffix = rest
				} else if k+1 < len(args) && (args[k+1].text == "" || strings.HasPrefix(args[k+1].text, ".")) {
					suffix = args[k+1].text
					k++
				}
				c = len(cluster)
			case 'e', 'f', 'l':
				// The option's argument is the rest of the cluster, or the
				// next word when the cluster ends here.
				if cluster[c] != 'l' {
					haveScript = true
				}
				if c+1 == len(cluster) {
					k++
				}
				c = len(cluster)
			}
		}
	}
	if !inPlace {
		return nil, false
	}
	if !haveScript && len(operands) > 0 {
		operands = operands[1:]
	}
	var targets []string
	opaque := suffix != "" && unresolvableWord(suffix)
	for _, file := range operands {
		if file == "-" {
			continue // standard input, which sed refuses to edit in place
		}
		if unresolvableWord(file) {
			opaque = true
			continue
		}
		targets = append(targets, file)
		if suffix != "" && !opaque {
			targets = append(targets, sedBackupName(file, suffix))
		}
	}
	return targets, opaque
}

// sedBackupName is the file sed -i keeps the original in: the name with the
// suffix appended, or — when the suffix holds `*` — the suffix with each `*`
// replaced by the file's base name, in the file's directory.
func sedBackupName(file, suffix string) string {
	dir, base := path.Split(file)
	if !strings.Contains(suffix, "*") {
		return file + suffix
	}
	return dir + strings.ReplaceAll(suffix, "*", base)
}

// teeWrites returns every file operand of tee. Its options take no arguments
// except --output-error, whose mode is attached with =.
func teeWrites(args []shellWord) ([]string, bool) {
	var targets []string
	opaque, endOfOptions := false, false
	for _, arg := range args {
		w := arg.text
		if !endOfOptions && w == "--" {
			endOfOptions = true
			continue
		}
		if !endOfOptions && len(w) > 1 && strings.HasPrefix(w, "-") {
			continue
		}
		if w == "-" {
			continue // standard output, not a file
		}
		if unresolvableWord(w) {
			opaque = true
			continue
		}
		targets = append(targets, w)
	}
	return targets, opaque
}

// copyWrites returns the paths cp (or, with move, mv) writes. Options that take
// a separate argument are -t/--target-directory and -S/--suffix; the rest are
// flags or carry their value after =.
func copyWrites(args []shellWord, move bool) ([]string, bool) {
	targetDir, haveTargetDir := "", false
	noTargetDir, endOfOptions := false, false
	backup, backupOpaque := false, false
	suffix := "~"
	var operands []string
	for k := 0; k < len(args); k++ {
		w := args[k].text
		if endOfOptions || w == "-" || !strings.HasPrefix(w, "-") {
			operands = append(operands, w)
			continue
		}
		if w == "--" {
			endOfOptions = true
			continue
		}
		if long, ok := strings.CutPrefix(w, "--"); ok {
			name, value, hasValue := strings.Cut(long, "=")
			switch name {
			case "target-directory":
				if !hasValue {
					if k+1 >= len(args) {
						return nil, false // cp/mv refuse a missing argument and write nothing
					}
					k++
					value = args[k].text
				}
				haveTargetDir, targetDir = true, value
			case "backup":
				if !hasValue {
					backup = true
				} else {
					switch value {
					case "none", "off":
						backup = false
						backupOpaque = false
					case "simple", "never", "existing", "nil":
						backup = true
					case "numbered", "t":
						backup = true
						backupOpaque = true
					default:
						backup = true
						if unresolvableWord(value) {
							backupOpaque = true
						}
					}
				}
			case "suffix":
				if !hasValue {
					if k+1 >= len(args) {
						return nil, false // cp/mv refuse a missing argument and write nothing
					}
					k++
					value = args[k].text
				}
				suffix = value
			case "no-target-directory":
				noTargetDir = true
			}
			continue
		}
		cluster := w[1:]
		for c := 0; c < len(cluster); c++ {
			switch cluster[c] {
			case 'b':
				backup = true
			case 'T':
				noTargetDir = true
			case 't', 'S':
				value := cluster[c+1:]
				if value == "" {
					if k+1 >= len(args) {
						return nil, false // cp/mv refuse a missing argument and write nothing
					}
					k++
					value = args[k].text
				}
				if cluster[c] == 't' {
					haveTargetDir, targetDir = true, value
				} else {
					suffix = value
				}
				c = len(cluster)
			}
		}
	}

	destTargets, opaque := copyTargets(operands, haveTargetDir, targetDir, noTargetDir, false, false)
	targets := destTargets
	if backup && len(destTargets) > 0 {
		if backupOpaque || unresolvableWord(suffix) {
			opaque = true
		} else {
			effSuffix := suffix
			if effSuffix == "" {
				effSuffix = "~"
			}
			for _, dst := range destTargets {
				targets = append(targets, dst+effSuffix)
			}
		}
	}
	if move {
		var sources []string
		switch {
		case haveTargetDir:
			sources = operands
		case len(operands) >= 2:
			sources = operands[:len(operands)-1]
		}
		var moveOpaque bool
		targets, moveOpaque = appendResolvable(targets, sources)
		opaque = opaque || moveOpaque
	}
	return targets, opaque
}

// copyTargets names what cp (or, with move, mv) writes once the options are
// read: the destination, or DIR/basename(source) for each source when the
// destination is a directory. With lone — ln, which links one operand into the
// current directory — a single operand is a source with no destination.
func copyTargets(operands []string, haveTargetDir bool, targetDir string, noTargetDir, move, lone bool) ([]string, bool) {
	var sources []string
	dir := ""
	switch {
	case haveTargetDir:
		sources, dir = operands, targetDir
	case lone && len(operands) == 1:
		sources, dir = operands, "."
	case len(operands) < 2:
		return nil, false // nothing to copy, or nowhere to copy it
	default:
		sources = operands[:len(operands)-1]
		dest := operands[len(operands)-1]
		if noTargetDir || (len(sources) == 1 && !strings.HasSuffix(dest, "/")) {
			if unresolvableWord(dest) {
				return nil, true
			}
			targets := []string{dest}
			if move {
				return appendResolvable(targets, sources)
			}
			return targets, false
		}
		dir = dest
	}
	if unresolvableWord(dir) {
		return nil, true
	}
	var targets []string
	opaque := false
	for _, source := range sources {
		base := path.Base(source)
		if unresolvableWord(base) {
			opaque = true
			continue
		}
		targets = append(targets, strings.TrimRight(dir, "/")+"/"+base)
	}
	if move {
		var moveOpaque bool
		targets, moveOpaque = appendResolvable(targets, sources)
		opaque = opaque || moveOpaque
	}
	return targets, opaque
}

// appendResolvable appends each path that can be named and reports whether
// any could not.
func appendResolvable(targets, paths []string) ([]string, bool) {
	opaque := false
	for _, p := range paths {
		if unresolvableWord(p) {
			opaque = true
			continue
		}
		targets = append(targets, p)
	}
	return targets, opaque
}
