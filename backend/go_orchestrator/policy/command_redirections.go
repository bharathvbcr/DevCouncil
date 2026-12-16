package policy

import "strings"

// withoutRedirections returns command with every unquoted word that is wholly
// a redirection operator removed, together with its target when that is the
// next word: `2>&1`, `>/dev/null`, `< f`, bash's `&>f`. A redirection may
// stand anywhere in a simple command, before the command name or between two
// of its words, and it is not a word of the command, so `git 2>&1 push` runs
// `git push` and `</dev/null devcouncil review record` runs the host. The
// rules that find a command and its subcommand by position read this text
// beside the line as written; it is an extra reading, so it can only add
// refusals. A quoted operator (`git '>' push`) is a literal word and stays.
func withoutRedirections(command string) string {
	spans := scanShellWords(command)
	out := make([]string, 0, len(spans))
	for i := 0; i < len(spans); i++ {
		sp := spans[i]
		if !sp.quotedHead {
			if sp.text == "&>" || sp.text == "&>>" {
				i++
				continue
			}
			if strings.HasPrefix(sp.text, "&>") {
				continue
			}
			if targetNext, isRedirect := redirectionPrefix(sp.text); isRedirect {
				if targetNext {
					i++
				}
				continue
			}
		}
		out = append(out, sp.raw)
	}
	return strings.Join(out, " ")
}

// withoutHostProgressOption drops the host's --progress option and its value
// from the words before the subcommand. The host removes it before it
// dispatches (presentationArgs in cmd/devcouncil), so
// `devcouncil --progress never review record` runs `review record`. The option
// and its value are stepped over only when both are fully literal: a computed
// value may itself be, or split into, the subcommand, so the line is refused.
// After the subcommand the words are left as they are.
func withoutHostProgressOption(args []shellWord) ([]shellWord, string) {
	computed := func(w shellWord) string {
		return "the host option `--progress` takes the value `" + w.text + "`, which the shell expands and may " +
			"split into the subcommand — possibly `devcouncil review record`, which only the harness may run — " +
			"so which host command runs cannot be read from the line. Spell the value out."
	}
	for i := 0; i < len(args); i++ {
		w := args[i]
		switch {
		case w.text == "--progress" && !w.expands:
			if i+1 < len(args) {
				if args[i+1].expands {
					return nil, computed(args[i+1])
				}
				i++
			}
		case strings.HasPrefix(w.text, "--progress="):
			if w.expands {
				return nil, computed(w)
			}
		default:
			return args[i:], ""
		}
	}
	return nil, ""
}
