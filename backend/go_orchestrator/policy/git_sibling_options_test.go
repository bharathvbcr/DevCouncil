package policy

import "testing"

// In another session's worktree git may record a commit and list branches. What
// rewrites either is refused, however git lets it be spelled.
func TestASiblingsHistoryIsNotRewrittenByASpelling(t *testing.T) {
	for line, refused := range map[string]bool{
		// `-S` and `-u` take the rest of their word, whatever letters it holds.
		"git commit -SKEYt --amend": true, "git commit -SABC --amend": true, "git commit -SABm --amend -m x": true, "git commit -unormalF --amend": true,
		"git commit -tC --amend": true, "git commit -Um --amend": true, "git commit --mess -C --amend": true, "git commit --am": true,
		"git commit -t --amend": true, // as it was, though git takes it for a template
		"git commit -m --amend": false, "git commit -SABC -m x": false, "git commit -am x": false, "git commit --message --amend": false,

		"git branch --unset-up": true, "git branch --edit-desc": true, "git branch --column --unset-upstream": true, "git branch --color new": true,
		"git branch --list --del x": true, "git branch --merged main": false, "git branch --column": false, "git branch --sort -committerdate": false,
		"git branch --contains HEAD": false, "git branch --format x --list": false, "git branch -a": false, "git branch --show-current": false,
	} {
		if why := siblingGitUnjudged(shellWords(line)[1:]); (why != "") != refused {
			t.Errorf("%s: %q, want refused=%v", line, why, refused)
		}
	}
}
