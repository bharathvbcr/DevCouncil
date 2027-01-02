package policy

import "strings"

// eachGitSubcommand splits command into shell command segments, strips unquoted
// shell comments, and invokes fn for every git invocation found in each segment
// with its lowercased subcommand name and following words (after stepping over
// redirections and git global options).
func eachGitSubcommand(command string, fn func(sub string, args []shellWord) bool) bool {
	for _, segment := range SplitCommandChain(command) {
		words := shellWords(segment)
		for i, w := range words {
			if !w.quotedHead && strings.HasPrefix(w.text, "#") {
				words = words[:i]
				break
			}
		}
		for i := 0; i < len(words); i++ {
			cmdWord := strings.TrimLeft(words[i].text, "({`$")
			if !isGitWord(cmdWord) {
				continue
			}
			// Leave `cmd /C 'git.exe ...'` to the cmd.exe rung so Windows `.exe`
			// invocation inside cmd.exe stays classified as an unreadable construct.
			if i > 0 && strings.HasSuffix(strings.ToLower(cmdWord), ".exe") && namesCmdProgram(words[0].text) {
				continue
			}
			j := i + 1
			for j < len(words) {
				if targetNext, isRedirect := redirectionWord(words[j]); isRedirect {
					j++
					if targetNext && j < len(words) {
						j++
					}
					continue
				}
				if !strings.HasPrefix(words[j].text, "-") {
					break
				}
				_, _, _, next := stepGitGlobalOption(words, j)
				j = next
			}
			if j < len(words) {
				sub := words[j].text
				if !words[j].anyQuoted {
					sub = strings.TrimRight(sub, ")`")
				}
				if fn(strings.ToLower(sub), words[j+1:]) {
					return true
				}
			}
		}
	}
	return false
}

// skipNextNonRedirect advances past any intervening redirections and then skips
// one non-redirection word (the value of a valued option).
func skipNextNonRedirect(args []shellWord, idx int) int {
	for idx < len(args) {
		if targetNext, isRedirect := redirectionWord(args[idx]); isRedirect {
			idx++
			if targetNext && idx < len(args) {
				idx++
			}
			continue
		}
		return idx + 1
	}
	return idx
}

// gitPushIsForce reports whether any `git push` invocation in command forces a
// non-fast-forward update via `-f` (standalone or in a short-flag cluster),
// `--force`, `--force-with-lease[=...]`, `--force-if-includes`, or a positional
// refspec prefixed with `+`, or makes the remote's branches equal to the ones
// here with `--mirror` or `--prune`.
func gitPushIsForce(command string) bool {
	return eachGitSubcommand(command, func(sub string, args []shellWord) bool {
		if sub != "push" {
			return false
		}
		return gitPushArgsForce(args)
	})
}

func gitPushArgsForce(args []shellWord) bool {
	pastEndOfOpts := false
	for i := 0; i < len(args); {
		if targetNext, isRedirect := redirectionWord(args[i]); isRedirect {
			i++
			if targetNext && i < len(args) {
				i++
			}
			continue
		}
		tok := args[i].text
		if !args[i].anyQuoted {
			tok = strings.TrimRight(tok, ")`")
		}
		if !pastEndOfOpts {
			if tok == "--" {
				pastEndOfOpts = true
				i++
				continue
			}
			if strings.HasPrefix(tok, "--") && len(tok) > 2 {
				name, _, hasEq := strings.Cut(strings.ToLower(tok), "=")
				if isGitPushForceLongFlag(name) {
					return true
				}
				if !hasEq && isGitPushValuedLongOption(name) {
					i = skipNextNonRedirect(args, i+1)
					continue
				}
				i++
				continue
			}
			if strings.HasPrefix(tok, "-") && len(tok) > 1 {
				skipNext := false
				for k := 1; k < len(tok); k++ {
					switch tok[k] {
					case 'f':
						return true
					case 'o':
						if k == len(tok)-1 {
							skipNext = true
						}
						k = len(tok) // rest of cluster is the option's value
					}
				}
				if skipNext {
					i = skipNextNonRedirect(args, i+1)
				} else {
					i++
				}
				continue
			}
		}
		// Any positional refspec starting with '+' forces a non-fast-forward
		// update, with or without an explicit remote.
		if len(tok) > 1 && tok[0] == '+' {
			return true
		}
		i++
	}
	return false
}

func isGitPushForceLongFlag(name string) bool {
	if name == "--force" || name == "--force-with-lease" || name == "--force-if-includes" {
		return true
	}
	if len(name) >= len("--force-w") && strings.HasPrefix("--force-with-lease", name) {
		return true
	}
	if len(name) >= len("--force-i") && strings.HasPrefix("--force-if-includes", name) {
		return true
	}
	// These delete what the remote has and this repository does not, and a mirror
	// overwrites the rest. Shorter than this, `--pr` is `--progress` as well.
	if len(name) >= len("--m") && strings.HasPrefix("--mirror", name) {
		return true
	}
	return len(name) >= len("--pru") && strings.HasPrefix("--prune", name)
}

func isGitPushValuedLongOption(name string) bool {
	for _, opt := range gitPushValuedOptions {
		if strings.HasPrefix(opt, name) {
			return true
		}
	}
	return false
}

// gitResetIsProtectedHard reports whether any `git reset` invocation in command
// passes `--hard` and targets a protected branch (`main` or `master`, including
// `origin/main`, `refs/heads/main`, and `refs/remotes/origin/main`).
func gitResetIsProtectedHard(command string) bool {
	return eachGitSubcommand(command, func(sub string, args []shellWord) bool {
		if sub != "reset" {
			return false
		}
		return gitResetArgsProtectedHard(args)
	})
}

func gitResetArgsProtectedHard(args []shellWord) bool {
	hard := false
	pastEndOfOpts := false
	var positionals []string
	for i := 0; i < len(args); {
		if targetNext, isRedirect := redirectionWord(args[i]); isRedirect {
			i++
			if targetNext && i < len(args) {
				i++
			}
			continue
		}
		tok := args[i].text
		if !args[i].anyQuoted {
			tok = strings.TrimRight(tok, ")`")
		}
		if !pastEndOfOpts {
			if tok == "--" {
				pastEndOfOpts = true
				i++
				continue
			}
			if strings.HasPrefix(tok, "--") && len(tok) > 2 {
				name, _, hasEq := strings.Cut(strings.ToLower(tok), "=")
				if isGitResetHardLongFlag(name) {
					hard = true
				} else if !hasEq && name == "--pathspec-from-file" {
					i = skipNextNonRedirect(args, i+1)
					continue
				}
				i++
				continue
			}
			if strings.HasPrefix(tok, "-") && len(tok) > 1 {
				i++
				continue
			}
		}
		positionals = append(positionals, tok)
		i++
	}
	if !hard {
		return false
	}
	for _, target := range positionals {
		if isProtectedBranchRef(target) {
			return true
		}
	}
	return false
}

// isGitResetHardLongFlag reports whether name is `--hard` or an unambiguous
// git long-option prefix (`--h`, `--ha`, `--har`). No other `git reset` option
// starts with `--h` (and `--help` is not a prefix of `--hard`).
func isGitResetHardLongFlag(name string) bool {
	return len(name) >= len("--h") && strings.HasPrefix("--hard", name)
}

// isProtectedBranchRef reports whether ref resolves to `main` or `master`
// (bare, `origin/<branch>`, `refs/heads/<branch>`, `refs/remotes/<remote>/<branch>`,
// or `remotes/<remote>/<branch>`, with optional revision suffixes such as `~1`,
// `^`, or `@{0}`).
func isProtectedBranchRef(ref string) bool {
	r := strings.ToLower(strings.TrimSpace(ref))
	if idx := strings.IndexAny(r, "~^@"); idx >= 0 {
		r = r[:idx]
	}
	switch {
	case r == "main" || r == "master":
		return true
	case r == "origin/main" || r == "origin/master":
		return true
	case strings.HasPrefix(r, "refs/heads/"):
		branch := strings.TrimPrefix(r, "refs/heads/")
		return branch == "main" || branch == "master"
	case strings.HasPrefix(r, "refs/remotes/"):
		rest := strings.TrimPrefix(r, "refs/remotes/")
		remote, branch, ok := strings.Cut(rest, "/")
		return ok && remote != "" && (branch == "main" || branch == "master")
	case strings.HasPrefix(r, "remotes/"):
		rest := strings.TrimPrefix(r, "remotes/")
		remote, branch, ok := strings.Cut(rest, "/")
		return ok && remote != "" && (branch == "main" || branch == "master")
	default:
		return false
	}
}
