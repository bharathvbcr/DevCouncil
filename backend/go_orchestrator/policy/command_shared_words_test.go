package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// The git-safety and whole-line rules split a line into words once and hand
// those words to several rules instead of letting each rule split the line
// again. That sharing is only sound while every rule is handed the words of
// the exact text it would have split itself. The tests below pin decisions
// that change when words are shared between two texts that look alike but
// are not the same: the raw command and the line collapseSpaces made of it,
// or the line as written and the same line with its redirections or
// substitutions removed.

// sharedWordsGate judges with the hard rules on and every program allowlisted,
// so the only refusals left are the ones the git-safety, harness-only and
// remote pull-request rules make.
func sharedWordsGate() (CommandGate, *dc.Task) {
	return CommandGate{HardRules: true}, &dc.Task{ID: "TASK-001", AllowedCommands: []string{"*"}}
}

// TestHookBypassIsReadFromEachReadingsOwnWords pins that a hook bypass found
// only once the redirections or a substitution are taken out of the line is
// still refused. The hook-bypass rules look for `git` and its subcommand by
// position. In `git update-ref< x y` the line as written splits into
// `update-ref<`, which is no subcommand; only the reading without the
// redirection has `update-ref` as a word. Likewise `$(echo b)` splits
// `git -c a=$(echo b) send-pack` so that only the reading with the
// substitution cut reaches `send-pack`. Splitting the line once and reusing
// those words for every reading would ask the bypass rules about the line as
// written each time, and these plumbing and config writes would be allowed.
func TestHookBypassIsReadFromEachReadingsOwnWords(t *testing.T) {
	gate, task := sharedWordsGate()
	for _, tc := range []struct {
		cmd, reason string
	}{
		{"git update-ref< x y", "Raw git plumbing (`git update-ref`) bypasses verification hooks and is not allowed."},
		{"git config> set a b", "Modifying git configuration (`git config`) is not allowed."},
		{"'git' > /dev/null send-pack", "Raw git plumbing (`git send-pack`) bypasses verification hooks and is not allowed."},
		{"git 2>&1 commit-tree HEAD^{tree}", "Raw git plumbing (`git commit-tree`) bypasses verification hooks and is not allowed."},
		{"git -c a=$(echo b) send-pack origin main", "Raw git plumbing (`git send-pack`) bypasses verification hooks and is not allowed."},
	} {
		for _, got := range []struct {
			name string
			d    Decision
		}{
			{"GitSafety", GitSafety(tc.cmd)},
			{"EvaluateCommand", gate.EvaluateCommand(tc.cmd, task)},
		} {
			name, d := got.name, got.d
			if d.Action != Deny || d.Rule != RuleCommandBypassFlag || d.Reason != tc.reason || d.Target != tc.cmd {
				t.Errorf("%s(%q) = %s %s %q (target %q); want deny %s %q (target %q)",
					name, tc.cmd, d.Action, d.Rule, d.Reason, d.Target, RuleCommandBypassFlag, tc.reason, tc.cmd)
			}
		}
	}
}

// TestWholeLineRulesReadTheRawCommandsClauses pins that the whole-line reading
// of a compound line keeps the commands a newline separates apart. Collapsing
// the line turns each newline into a space, so `gh pr` and `merge 5` on two
// lines read as `gh pr merge 5`, and `devcouncil` and `review record …` as one
// harness command. Neither line runs either command: the gate allows them.
// If the harness-only and remote pull-request rules were handed the words of
// the collapsed line, as the git-safety rule is, instead of the raw command's
// own clauses, each would refuse a command nobody runs.
func TestWholeLineRulesReadTheRawCommandsClauses(t *testing.T) {
	gate, task := sharedWordsGate()
	for _, cmd := range []string{
		"gh pr\nmerge 5",
		"gh\npr merge 5",
		"devcouncil\nreview record --file r.json",
		"devcouncil review\nrecord --file r.json",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if d.Action != Allow || d.Rule != RuleNone || d.Target != cmd {
			t.Errorf("EvaluateCommand(%q) = %s %s (target %q); want allow with no rule (target %q): "+
				"the newline separates two commands", cmd, d.Action, d.Rule, d.Target, cmd)
		}
	}
}

// TestNestedGitSafetyReadsTheCollapsedLinesOwnWords pins the warning, and the
// exact text it names, for a dry-run push inside a shell command string whose
// closing quote is followed by a line continuation. In the raw command the
// backslash-newline joins the next word onto the end of the string, so the
// shell reads `--dry-rungit`; the collapsed line the gate judges holds the
// continuation as `\ `, and its first reading keeps `--dry-run` and `git`
// apart, which is a dry run to a protected branch: a warning naming
// `git   push origin main --dry-run git`. The whole-line check judges the
// collapsed line, so the command strings it recurses into must come from the
// collapsed line's words too. Reusing the words already split from the raw
// command, because they are at hand, reads `--dry-rungit`, which is not a dry
// run, and turns the warning into a remote-push refusal naming other text.
func TestNestedGitSafetyReadsTheCollapsedLinesOwnWords(t *testing.T) {
	gate, task := sharedWordsGate()
	for _, tc := range []struct {
		cmd, target string
	}{
		{"true && sh -c \"git 2>&1 push origin main --dry-run\"\\\ngit status", "git   push origin main --dry-run git"},
		{"echo begin; sh -c \"git >/dev/null push origin main --dry-run\"\\\ngit status", "git   push origin main --dry-run git"},
		{"true && bash -c \"git 2>&1 push origin master --dry-run\"\\\ngit log", "git   push origin master --dry-run git"},
	} {
		d := gate.EvaluateCommand(tc.cmd, task)
		if d.Action != Warn || d.Rule != RuleCommandProtectedPush || d.Target != tc.target {
			t.Errorf("EvaluateCommand(%q) = %s %s (target %q); want warn %s (target %q)",
				tc.cmd, d.Action, d.Rule, d.Target, RuleCommandProtectedPush, tc.target)
		}
	}
}
