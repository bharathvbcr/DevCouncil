package policy

import "strings"

// gitPushValuedOptions are the git push long options that take their value
// as the next word when written without '='.
var gitPushValuedOptions = []string{"--repo", "--receive-pack", "--exec", "--push-option"}

// everyGitPushIsDryRun reports whether the clause holds at least one git push
// invocation and every one of them is a dry run, read from the words git
// itself is handed. It narrows the command.remote_push exemption, which
// gitSafetyVariant grants only when pushDryRunFlagRe also matches: that
// pattern reads --dry-run or -n anywhere in the line, so a shell comment
// (`git push origin feat # --dry-run`), a push-option value
// (`git push -o -n origin feat`), a later --no-dry-run, a redirection target
// (`git push origin feat <> -n`) or a command substitution
// (`git push origin feat $(git push --dry-run origin feat)`) excused a real
// push on its own.
//
// Read here: words after an unquoted `#` are dropped; a redirection operator
// and its target are not git's; the value of -o/--push-option/--repo/
// --receive-pack/--exec does not count; nothing after `--` counts; the last
// of --dry-run/-n and --no-dry-run wins. A push holding any word the shell
// can change — a substitution, a parameter or arithmetic expansion, $'…', a
// brace or glob pattern, an unquoted leading `~` — is not a dry run, because
// the text git is handed is not in the line. A clause this scan cannot split
// the way both sh and bash do (bash's `&>`) is not a dry run.
func everyGitPushIsDryRun(text string) bool {
	segments, ok := pushScanSegments(text)
	if !ok {
		return false
	}
	found := false
	for _, segment := range segments {
		words := shellWords(segment)
		for i, w := range words {
			if !w.quotedHead && strings.HasPrefix(w.text, "#") {
				words = words[:i]
				break
			}
		}
		for i := 0; i < len(words); i++ {
			if !isGitWord(strings.TrimLeft(words[i].text, "({`$")) {
				continue
			}
			j := i + 1
			for j < len(words) {
				if !words[j].quotedHead {
					if targetNext, isRedirect := redirectionPrefix(words[j].text); isRedirect {
						j++
						if targetNext {
							j++
						}
						continue
					}
				}
				if !strings.HasPrefix(words[j].text, "-") {
					break
				}
				_, _, _, j = stepGitGlobalOption(words, j)
			}
			if j >= len(words) || words[j].text != "push" {
				continue
			}
			found = true
			for _, w := range words[j+1:] {
				if !literalPushWord(w) {
					return false
				}
			}
			args, ok := pushArgsWithoutRedirects(words[j+1:])
			if !ok || !gitPushArgsDryRun(args) {
				return false
			}
		}
	}
	return found
}

// pushScanSegments splits a clause at the operators that separate commands —
// `;`, `&`, `|` and newlines — outside quotes, keeping a descriptor
// duplication (`2>&1`, `<&3`) inside its command. It reports false for an
// unquoted `&>`, which bash reads as a redirection of the command before it
// and sh as a background `&`: the two shells hand git different words.
func pushScanSegments(text string) ([]string, bool) {
	var out []string
	var cur strings.Builder
	quote := rune(0)
	runes := []rune(text)
	for i := 0; i < len(runes); {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			cur.WriteString(string(runes[i:next]))
			quote = nq
			i = next
			continue
		}
		r := runes[i]
		if quote == 0 && r == '&' {
			if i > 0 && (runes[i-1] == '>' || runes[i-1] == '<') {
				cur.WriteRune(r)
				i++
				continue
			}
			if i+1 < len(runes) && runes[i+1] == '>' {
				return nil, false
			}
		}
		if quote == 0 && (r == ';' || r == '&' || r == '|' || r == '\n' || r == '\r') {
			out = append(out, cur.String())
			cur.Reset()
			i++
			continue
		}
		cur.WriteRune(r)
		i++
	}
	return append(out, cur.String()), true
}

// literalPushWord reports whether sh hands git this word exactly as
// shellWords reads it: no expansion character where sh expands it, no $'…'
// or $"…", and no unquoted leading `~`, which sh replaces with a home
// directory, $PWD or $OLDPWD.
func literalPushWord(w shellWord) bool {
	if w.expands || w.ansiC {
		return false
	}
	return w.quotedHead || !strings.HasPrefix(w.text, "~")
}

// pushArgsWithoutRedirects returns the words of a git push that git itself
// is handed: a redirection operator and its target are the shell's, so
// `git push origin feat <> -n` opens a file named -n and pushes for real.
// Only an unquoted word that is wholly a redirection (`<>`, `2>x`, `2>&1`)
// is stepped over, with the next word when the target is not in the
// operator's own word. Any other word holding `<` or `>` — an operator glued
// to an argument, a quoted one — and an operator whose target is missing
// cannot be bounded, and it reports false.
func pushArgsWithoutRedirects(words []shellWord) ([]shellWord, bool) {
	args := make([]shellWord, 0, len(words))
	for i := 0; i < len(words); i++ {
		w := words[i]
		if !strings.ContainsAny(w.text, "<>") {
			args = append(args, w)
			continue
		}
		if w.anyQuoted {
			return nil, false
		}
		targetIsNextWord, isRedirect := redirectionPrefix(w.text)
		if !isRedirect {
			return nil, false
		}
		if targetIsNextWord {
			if i+1 >= len(words) {
				return nil, false
			}
			i++
		}
	}
	return args, true
}

// gitPushArgsDryRun reports whether git push, given these arguments, runs as
// a dry run.
func gitPushArgsDryRun(args []shellWord) bool {
	dryRun := false
	for i := 0; i < len(args); i++ {
		tok := args[i].text
		switch {
		case tok == "--":
			return dryRun
		case tok == "--dry-run":
			dryRun = true
		case strings.HasPrefix("--no-dry-run", tok) && len(tok) > len("--no-"):
			// --no-dry-run, or a prefix git may expand to it.
			dryRun = false
		case strings.HasPrefix(tok, "--"):
			if strings.Contains(tok, "=") || len(tok) == 2 {
				continue
			}
			// git accepts any unambiguous prefix of a long option, so
			// `--push` is --push-option and takes the next word.
			for _, opt := range gitPushValuedOptions {
				if strings.HasPrefix(opt, tok) {
					i++
					break
				}
			}
		case strings.HasPrefix(tok, "-") && len(tok) > 1:
			// A short-option cluster: -o takes the rest of the word, or the
			// next word when it ends the cluster.
			for k := 1; k < len(tok); k++ {
				if tok[k] == 'o' {
					if k == len(tok)-1 {
						i++
					}
					break
				}
				if tok[k] == 'n' {
					dryRun = true
				}
			}
		}
	}
	return dryRun
}
