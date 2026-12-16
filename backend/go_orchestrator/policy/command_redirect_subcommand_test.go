package policy

import (
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// A redirection may stand anywhere in a simple command — before the command
// name and between any two of its words — and is not one of its words. The
// rules that find git's, gh's and the host's subcommand by position read the
// command the way the shell does. Every refused row below was allowed at
// aa892335f.

func redirectSubcommandGate() (CommandGate, *dc.Task) {
	return CommandGate{HardRules: true}, &dc.Task{ID: "TASK-001", AllowedCommands: []string{
		"git *", "gh *", "echo *", "devcouncil *", "dev *", "dcstore *", "sh *", "*",
	}}
}

// refusedAsPush reports whether EvaluateCommand refused a line that may push
// at least as strictly as command.remote_push, and git safety on its own
// reads it as a push. The closed git subcommand allowlist
// (RuleCommandGitReadArgument, hard) runs after git safety and outranks its
// held soft refusal; it reads the word after a redirection it does not model
// (`&>f`, `{fd}>f`, `2>$(…)`) or a computed word as the subcommand, which is
// not allowlisted. Either refusal blocks the push; the git-safety reading is
// what these rows pin.
func refusedAsPush(cmd string, d Decision) bool {
	if !d.Blocked() || GitSafety(cmd).Rule != RuleCommandRemotePush {
		return false
	}
	return d.Rule == RuleCommandRemotePush || (d.Rule == RuleCommandGitReadArgument && d.Severity == Hard)
}

func TestRemotePushIsReadPastRedirections(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		// Reported (P1).
		"git >/dev/null push origin feat",
		"git 2>&1 push origin feat",
		"git 2>&1 push -n origin feat --no-dry-run",
		"git &>/dev/null push -n origin feat --no-dry-run",
		// Further spellings.
		"git 1>/dev/null push origin feat",
		"git 2>/dev/null push origin feat",
		"git > /dev/null push origin feat",
		"git 2> /dev/null push origin feat",
		"git >>log push origin feat",
		"git >> log push origin feat",
		"git >|log push origin feat",
		"git <>f push origin feat",
		"git </dev/null push origin feat",
		"git < /dev/null push origin feat",
		"git 0<&- push origin feat",
		"git >&2 push origin feat",
		"git 2>&1 >/dev/null push origin feat",
		"git 2>&1 1>&2 >log push origin feat",
		"git &>>log push origin feat",
		"git &> log push origin feat",
		"git>/dev/null push origin feat",
		`git 2>"a b" push origin feat`,
		"git 2>$(echo log) push origin feat",
		"git {fd}>log push origin feat",
		"git --no-pager >/dev/null push origin feat",
		"git -c core.pager=cat 2>&1 push origin feat",
		"git 2>&1 -c core.pager=cat push origin feat",
		"git 2>&1 push -n origin feat 2>&1 --no-dry-run",
		"/usr/bin/git 2>&1 push origin feat",
		"true; git 2>&1 push origin feat",
		"echo x | git 2>&1 push origin feat",
		"(git 2>&1 push origin feat)",
		// Inside a shell command string (see also
		// TestRemotePushIsReadInsideShellCommandStrings).
		"sh -c 'git 2>&1 push origin feat'",
		"bash -c 'git >/dev/null push origin feat'",
		`sh -c "git 2>&1 push origin feat"`,
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !refusedAsPush(cmd, d) {
			t.Errorf("%q may push and must be denied under %s (or the hard %s), got %s (%s); git safety alone: %s",
				cmd, RuleCommandRemotePush, RuleCommandGitReadArgument, d.Action, d.Rule, GitSafety(cmd).Rule)
		}
	}
}

// specificRedirectSubcommandGate allowlists the programs by name instead of
// `*`, so a refusal cannot come from a soft command.not_allowed.
func specificRedirectSubcommandGate() (CommandGate, *dc.Task) {
	return CommandGate{HardRules: true}, &dc.Task{ID: "TASK-001", AllowedCommands: []string{
		"git *", "gh *", "sh *", "bash *", "true", "echo *",
	}}
}

// A command line handed to sh or bash with -c is read by git safety the way
// the shell reads it: a redirection between `git` and its subcommand, or a
// subcommand the shell computes, is as much a push inside the -c string as
// outside it. Every row was allowed at 1bca60f0f, under both allowlists.
func TestRemotePushIsReadInsideShellCommandStrings(t *testing.T) {
	for _, mk := range []func() (CommandGate, *dc.Task){redirectSubcommandGate, specificRedirectSubcommandGate} {
		gate, task := mk()
		for _, cmd := range []string{
			// Reported.
			"sh -c 'git 2>&1 push origin feat'",
			"bash -c 'git 2>&1 push origin feat'",
			"bash -c 'git >/dev/null push origin feat'",
			`sh -c "git 2>&1 push origin feat"`,
			`sh -c "git >/dev/null push origin feat"`,
			"bash -lc 'git 2>&1 push origin feat'",
			"sh -xc 'git 2>&1 push origin feat'",
			"true && sh -c 'git 2>&1 push origin feat'",
			"sh -c 'git $(echo push) origin feat'",
			"bash -c 'git $(echo push) origin feat'",
			"sh -c 'git ${x:-push} origin feat'",
			"true && sh -c 'git ${x:-push} origin feat'",
			// Further spellings.
			`sh -c "bash -c 'git 2>&1 push origin feat'"`,
			"sh -c 'true; git 2>&1 push origin feat'",
		} {
			d := gate.EvaluateCommand(cmd, task)
			if !d.Blocked() || d.Rule != RuleCommandRemotePush {
				t.Errorf("%v: %q may push and must be denied under %s, got %s (%s)",
					task.AllowedCommands, cmd, RuleCommandRemotePush, d.Action, d.Rule)
			}
		}
	}
}

// A -c string that does not push stays allowed.
func TestShellCommandStringsThatDoNotPushStayAllowed(t *testing.T) {
	for _, mk := range []func() (CommandGate, *dc.Task){redirectSubcommandGate, specificRedirectSubcommandGate} {
		gate, task := mk()
		for _, cmd := range []string{
			"sh -c 'git 2>&1 status'",
			"bash -c 'git log >/dev/null'",
			"sh -c 'git 2>&1 push -n origin feat'",
			`sh -c "echo 'git 2>&1 push origin feat'"`,
		} {
			if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
				t.Errorf("%v: %q must stay allowed, got %s (%s): %s", task.AllowedCommands, cmd, d.Action, d.Rule, d.Reason)
			}
		}
	}
}

// A reading that finds a push (soft) must not hide a hard git-safety refusal
// that another reading or the hook-bypass rules find on the same line. Main
// read `env -i git push origin feat -n `echo t“ as a dry run and refused its
// `env -i` (hard); the substitution-cut reading finds a push, and returning on
// that first soft refusal let a grant clear a push that also strips the
// managed hooks.
func TestSoftGitSafetyReadingDoesNotHideHardRefusal(t *testing.T) {
	for _, mk := range []func() (CommandGate, *dc.Task){redirectSubcommandGate, specificRedirectSubcommandGate} {
		gate, task := mk()
		for cmd, want := range map[string]RuleID{
			"env -i git push origin feat -n `echo t`":                    RuleCommandBypassFlag,
			"env -i g''it push origin feat -o x -n 3>&-`echo t` ~- then": RuleCommandBypassFlag,
			"env -i git push origin feat":                                RuleCommandBypassFlag,
			"env -i /usr/bin/git >(cat)b.txt 'sq $x' \\#":                RuleCommandBypassFlag,
			"sh -c 'git push origin feat' && sh -c 'git commit -n -m x'": RuleCommandBypassFlag,
			"git push origin feat; sh -c 'git push --force origin feat'": RuleCommandForcePush,
			"sh -c 'git push origin feat; sh -c \"git commit -n -m x\"'": RuleCommandBypassFlag,
		} {
			d := gate.EvaluateCommand(cmd, task)
			if d.Action != Deny || d.Severity != Hard || d.Rule != want {
				t.Errorf("%v: %q = %s/%s/%s (%s); want deny/hard/%s",
					task.AllowedCommands, cmd, d.Action, d.Severity, d.Rule, d.Reason, want)
			}
		}
	}
}

func TestRemotePrMutationIsReadPastRedirections(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		// Reported (P1, P3).
		"gh 2>&1 pr merge 5",
		"gh api 2>&1 -X PUT repos/o/r/pulls/5/merge",
		"echo x &>/dev/null gh pr merge 5",
		">/dev/null gh pr merge 5",
		// Further spellings.
		"gh >/dev/null pr merge 5",
		"gh 2>/dev/null pr close 5",
		"gh 1>&2 pr reopen 5",
		"gh 2>&1 >/dev/null pr merge 5",
		"gh -R o/r 2>&1 pr merge 5",
		"gh 2>&1 -R o/r pr merge 5",
		"gh>/dev/null pr merge 5",
		"gh pr>/dev/null merge 5",
		"gh &>/dev/null pr merge 5",
		"gh &>>log pr merge 5",
		"2>&1 gh pr merge 5",
		"</dev/null gh pr merge 5",
		"gh 2> err pr merge 5",
		"gh 3>&- pr merge 5",
		"gh >|log pr merge 5",
		"gh 0<&- pr merge 5",
		"gh api 2>&1 repos/o/r/pulls/5 -f state=closed",
		"gh api >/dev/null --method PATCH repos/o/r/pulls/5 -f state=closed",
		"true && gh 2>&1 pr merge 5",
		"sh -c 'gh 2>&1 pr merge 5'",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePrMutation {
			t.Errorf("%q may mutate a pull request and must be denied under %s, got %s (%s)", cmd, RuleCommandRemotePrMutation, d.Action, d.Rule)
		}
	}
}

func TestHarnessOnlyIsReadPastRedirections(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		// Reported (P1, P3).
		"devcouncil 2>&1 review record x",
		"</dev/null devcouncil review record x",
		// Further spellings.
		"devcouncil >/dev/null review record x",
		"devcouncil>/dev/null review record x",
		"devcouncil review>/dev/null record x",
		"devcouncil &>/dev/null review record x",
		"echo x &>/dev/null devcouncil review record x",
		"2>&1 devcouncil review record x",
		">log devcouncil review record x",
		"dev 2>&1 review record x",
		"devcouncil 2>&1 1>&2 review record x",
		"devcouncil 2> err review record x",
		"devcouncil >|log review record x",
		"devcouncil 0<&- review record x",
		"</dev/null dcstore review-append --task T",
		">/dev/null dcstore serve",
		"sh -c 'devcouncil 2>&1 review record x'",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandHarnessOnly {
			t.Errorf("%q records a review and must be denied under %s, got %s (%s)", cmd, RuleCommandHarnessOnly, d.Action, d.Rule)
		}
	}
}

// Spellings another rung already refused at aa892335f (a here-string, a -C
// directory change, a redirection after `pr` or `review`, ANSI-C quoting).
// Pinned so they stay refused.
func TestRedirectedSubcommandsAlreadyRefusedStayRefused(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		"git <<<x push origin feat",
		"git <<< 'a b' push origin feat",
		"git -C . 2>&1 push origin feat",
		"git $'push' origin feat",
		"gh pr 2>&1 merge 5",
		"gh pr >/dev/null merge 5",
		"gh <<<x pr merge 5",
		"devcouncil review 2>&1 record x",
		"devcouncil review >/dev/null record x",
		"devcouncil <<<x review record x",
		"devcouncil review --progress never record x",
		"devcouncil review --progress never list",
	} {
		if d := gate.EvaluateCommand(cmd, task); !d.Blocked() {
			t.Errorf("%q must stay denied, got %s (%s)", cmd, d.Action, d.Rule)
		}
	}
}

// A subcommand word the shell computes is not in the line, so the gate
// cannot tell it is not the guarded action: git's is read as a push, gh's as
// a pull-request mutation. A computed option value before the subcommand
// (`-c x=$(echo y)`, `-R $(echo o/r)`) does not hide it, and the host's
// --progress option before its subcommand is stepped over as the host does.
// Every row was allowed at aa892335f except where marked.
func TestComputedSubcommandIsReadAsTheGuardedAction(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, tc := range []struct {
		cmd  string
		rule RuleID
	}{
		// Reported (P2).
		{"git ${x:-push} origin feat", RuleCommandRemotePush},
		{"git $(echo push) origin feat", RuleCommandRemotePush},
		{"git `echo push` origin feat", RuleCommandRemotePush},
		{"git p$(echo)ush origin feat", RuleCommandRemotePush},
		// Further spellings.
		{"git $x origin feat", RuleCommandRemotePush},
		{`git "$x" origin feat`, RuleCommandRemotePush},
		{"git pu{sh,} origin feat", RuleCommandRemotePush},
		{"git pus[h] origin feat", RuleCommandRemotePush},
		{"git -c a=b $(echo push) origin feat", RuleCommandRemotePush},
		{"git --no-pager `echo push` origin feat", RuleCommandRemotePush},
		{"git 2>&1 $(echo push) origin feat", RuleCommandRemotePush},
		{">/dev/null git $(echo push) origin feat", RuleCommandRemotePush},
		{"git -c x=$(echo y) push origin feat", RuleCommandRemotePush},
		// Inside a shell command string; allowed at 4f49d739c.
		{"sh -c 'git $(echo push) origin feat'", RuleCommandRemotePush},
		{"bash -c 'git ${x:-push} origin feat'", RuleCommandRemotePush},
		{"gh $(echo pr) merge 5", RuleCommandRemotePrMutation},
		{"gh `echo pr` merge 5", RuleCommandRemotePrMutation},
		{"gh p$(echo)r merge 5", RuleCommandRemotePrMutation},
		{"gh -R $(echo o/r) pr merge 5", RuleCommandRemotePrMutation},
		{"gh --repo $(echo o/r) pr merge 5", RuleCommandRemotePrMutation},
		// Refused at aa892335f as an unverifiable operand.
		{"gh ${c:-pr} merge 5", RuleCommandRemotePrMutation},
		{"devcouncil --progress never review record x", RuleCommandHarnessOnly},
		{"devcouncil --progress=never review record x", RuleCommandHarnessOnly},
		{"devcouncil --progress $p review record x", RuleCommandHarnessOnly},
	} {
		d := gate.EvaluateCommand(tc.cmd, task)
		if tc.rule == RuleCommandRemotePush {
			if !refusedAsPush(tc.cmd, d) {
				t.Errorf("%q must be denied under %s (or the hard %s), got %s (%s)",
					tc.cmd, tc.rule, RuleCommandGitReadArgument, d.Action, d.Rule)
			}
			continue
		}
		if !d.Blocked() || d.Rule != tc.rule {
			t.Errorf("%q must be denied under %s, got %s (%s)", tc.cmd, tc.rule, d.Action, d.Rule)
		}
	}
}

// The host's --progress option is stepped over only when the option word and
// its value are fully literal. A value with an expansion inside quotes
// (`--progress="$p"`, `"--progress=$p"`) is refused as an expanding first host
// word, as it was at 8c42e29af and aa892335f; c7a2cd29b stepped over it and
// allowed every deny row here. The literal spellings keep their c7a2cd29b
// readings.
func TestHostProgressOptionIsSteppedOverOnlyWhenLiteral(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		`devcouncil --progress="$p" status`,
		`devcouncil --progress="$p" review list`,
		`devcouncil --progress="$p"`,
		`devcouncil "--progress=$p" status`,
		`devcouncil "--progress=$p" review list`,
		`devcouncil "--progress=$p"`,
		`devcouncil "--progress='$p'" status`,
		`devcouncil "--progress='$p'" review list`,
		`devcouncil "--progress='$p'"`,
		`devcouncil --progress="$(echo never)" status`,
		`devcouncil --progress="$(echo never)" review list`,
		`devcouncil --progress="$(echo never)"`,
		`devcouncil "--progress=$(echo never)" status`,
		`devcouncil "--progress=$(echo never)" review list`,
		`devcouncil "--progress=$(echo never)"`,
		"devcouncil \"--progress=`echo never`\" status",
		"devcouncil \"--progress=`echo never`\" review list",
		"devcouncil \"--progress=`echo never`\"",
		`devcouncil --progress="${p}" status`,
		`devcouncil --progress="${p}" review list`,
		`devcouncil --progress="${p}"`,
		`devcouncil "--progress=$'never'" status`,
		`devcouncil "--progress=$'never'" review list`,
		`devcouncil "--progress=$'never'"`,
		`devcouncil --progress=nev"$e"r status`,
		`devcouncil --progress=nev"$e"r review list`,
		`devcouncil --progress=nev"$e"r`,
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandHarnessOnly {
			t.Errorf("%q must be denied under %s, got %s (%s)", cmd, RuleCommandHarnessOnly, d.Action, d.Rule)
		}
	}
	for _, cmd := range []string{
		"devcouncil --progress never review record x",
		"devcouncil --progress=never review record x",
		"devcouncil '--progress=never' review record x",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandHarnessOnly {
			t.Errorf("%q must be denied under %s, got %s (%s)", cmd, RuleCommandHarnessOnly, d.Action, d.Rule)
		}
	}
	for _, cmd := range []string{
		"devcouncil --progress never review list",
		"devcouncil --progress=never status",
		"devcouncil --progress never status",
		"devcouncil --progress=never review list",
		"devcouncil --progress 'never' review list",
		`devcouncil "--progress=never" status`,
		`devcouncil '--progress=never' review subject`,
		`devcouncil "--progress" "never" status`,
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q must stay allowed, got %s (%s): %s", cmd, d.Action, d.Rule, d.Reason)
		}
	}
}

// What the shell reads as data stays data, and a redirection around a
// harmless command does not make it refused.
func TestRedirectionsAroundHarmlessCommandsStayAllowed(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		"git status 2>&1",
		"git log >/dev/null",
		"git 2>/dev/null status",
		"git 2>/dev/null log --oneline",
		"gh pr view 5 2>&1",
		"gh 2>&1 pr view 5",
		"gh pr list >/dev/null",
		"gh >/dev/null pr list",
		"git push -n origin feat",
		"git push --dry-run origin feat 2>&1",
		"git push -n origin feat 2>&1",
		"git 2>&1 push -n origin feat",
		"git 2>&1 push --dry-run origin feat",
		"git >/dev/null push --dry-run origin feat",
		"devcouncil review list 2>&1",
		"devcouncil 2>&1 review list",
		"devcouncil --progress never review list",
		// Text that mentions the commands is not a run of them.
		`echo "git 2>&1 push origin feat"`,
		`echo 'gh 2>&1 pr merge 5'`,
		"grep -r git $dir",
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q must stay allowed, got %s (%s): %s", cmd, d.Action, d.Rule, d.Reason)
		}
	}
}

// Quoted operators are literal words, not redirections: git is asked for a
// subcommand named `>`. Git safety does not read that as a push, but `>` is
// not on the closed git subcommand allowlist, which refuses it (hard).
func TestQuotedOperatorIsAnUnallowlistedGitSubcommand(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		"git '>' push origin feat",
		`git \> push origin feat`,
		`git ">" push origin feat`,
		"'git' '>' push origin feat",
		`"git" ">" push origin feat`,
	} {
		if g := GitSafety(cmd); g.Blocked() {
			t.Errorf("GitSafety(%q) = %s (%s); a quoted `>` is not a redirection, so this is not a push", cmd, g.Action, g.Rule)
		}
		d := gate.EvaluateCommand(cmd, task)
		if d.Action != Deny || d.Severity != Hard || d.Rule != RuleCommandGitReadArgument {
			t.Errorf("%q = %s/%s (%s); want deny/hard/%s", cmd, d.Action, d.Severity, d.Rule, RuleCommandGitReadArgument)
		}
	}
}

func TestWithoutRedirections(t *testing.T) {
	for _, tc := range []struct {
		in   string
		bash bool
		want string
	}{
		{"git 2>&1 push origin feat", false, "git   push origin feat"},
		{"git>/dev/null push", false, "git  push"},
		{"git '>' push", false, "git '>' push"},
		{`git \> push`, false, `git \> push`},
		{"a &>f b", false, "a &  b"},
		{"a &>f b", true, "a   b"},
		{"a &&>f b", true, "a &&  b"},
		{"diff <(ls) >(cat)", false, "diff <(ls) >(cat)"},
		{"a2>x b", false, "a2  b"},
		{"cat <<EOF\ngit push\nEOF\ngh pr view", false, "cat  \ngh pr view"},
		{"cat <<-'E'\n\tgit push\n\tE\nls", false, "cat  \nls"},
		{"git 2>$(echo a b) push", false, "git   push"},
	} {
		if got := withoutRedirections(tc.in, tc.bash); got != tc.want {
			t.Errorf("withoutRedirections(%q, %v) = %q, want %q", tc.in, tc.bash, got, tc.want)
		}
	}
}

// A backslash before a newline is a line continuation: the shell removes
// both characters before it splits words, so a continuation next to a
// redirection does not move the subcommand. Every row was allowed at
// 4b9c5dc94, under both allowlists.
func TestSubcommandIsReadPastLineContinuations(t *testing.T) {
	for _, mk := range []func() (CommandGate, *dc.Task){redirectSubcommandGate, specificRedirectSubcommandGate} {
		gate, task := mk()
		for _, tc := range []struct {
			cmd  string
			rule RuleID
		}{
			{"git 2>&1 \\\npush origin feat", RuleCommandRemotePush},
			{"git \\\n2>&1 push origin feat", RuleCommandRemotePush},
			{"git >/dev/null \\\n  push origin feat", RuleCommandRemotePush},
			{"gh \\\n2>&1 pr merge 5", RuleCommandRemotePrMutation},
			{"gh 2>&1 \\\npr merge 5", RuleCommandRemotePrMutation},
		} {
			d := gate.EvaluateCommand(tc.cmd, task)
			if !d.Blocked() || d.Rule != tc.rule {
				t.Errorf("%v: %q must be denied under %s, got %s (%s)", task.AllowedCommands, tc.cmd, tc.rule, d.Action, d.Rule)
			}
		}
		for _, cmd := range []string{
			"git 2>&1 \\\nstatus",
			"gh \\\n2>&1 pr view 5",
			"echo 'git 2>&1 \\\npush origin feat'",
		} {
			if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
				t.Errorf("%v: %q must stay allowed, got %s (%s): %s", task.AllowedCommands, cmd, d.Action, d.Rule, d.Reason)
			}
		}
	}
}

func TestWithoutLineContinuations(t *testing.T) {
	for _, tc := range []struct{ in, want string }{
		{"git \\\npush", "git push"},
		{"git 2>&1 \\\npush", "git 2>&1 push"},
		// collapseSpaces leaves a continuation as a backslash and a space.
		{"git 2>&1 \\ push", "git 2>&1 push"},
		{`echo "a \` + "\n" + `b"`, `echo "a b"`},
		{"echo 'a \\\nb'", "echo 'a \\\nb'"},
		{`echo \\ x`, `echo \\ x`},
		{`a\b`, `a\b`},
	} {
		if got := withoutLineContinuations(tc.in); got != tc.want {
			t.Errorf("withoutLineContinuations(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

// A quoted or escaped git binary word is still git, and a redirection after
// it is still not a word of the command: the redirection-stripped reading is
// dequoted too. Every refused row was allowed under a `*` allowlist at
// 6e068f3fe. Quoted operators stay literal words.
func TestQuotedGitWordIsReadPastRedirections(t *testing.T) {
	gate, task := redirectSubcommandGate()
	for _, cmd := range []string{
		"'git' 2>&1 push origin feat",
		`"git" >/dev/null push origin feat`,
		"g''it 2>&1 push origin feat",
		"g''it >/dev/null push origin feat",
		`g\it 2>&1 push origin feat`,
		"'/usr/bin/git' 2>&1 push origin feat",
	} {
		d := gate.EvaluateCommand(cmd, task)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush {
			t.Errorf("%q may push and must be denied under %s, got %s (%s)", cmd, RuleCommandRemotePush, d.Action, d.Rule)
		}
	}
	// Quoted operators: TestQuotedOperatorIsAnUnallowlistedGitSubcommand.
	for _, cmd := range []string{
		"'git' 2>&1 status",
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Blocked() {
			t.Errorf("%q must stay allowed, got %s (%s): %s", cmd, d.Action, d.Rule, d.Reason)
		}
	}
}
