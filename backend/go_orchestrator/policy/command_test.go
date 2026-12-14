package policy

import (
	"os"
	"reflect"
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// parityFixture is a frozen snapshot of the deleted Python TaskPolicyEngine
// over a corpus. Do not regenerate it from Python; the engine is gone.
const parityFixture = "../../testdata/command-parity.tsv"

// These must match the fixture header.
var (
	parityTaskAllowed   = []string{"pytest *", "go test *", "make build", ".venv/bin/dev *"}
	parityGlobalAllowed = []string{"npm install"}
)

func parityTask() *dc.Task {
	return &dc.Task{ID: "TASK-001", Title: "parity", AllowedCommands: parityTaskAllowed}
}

type parityRow struct {
	section string
	command string
	want    string
	line    int
}

func loadParity(t *testing.T) []parityRow {
	t.Helper()
	raw, err := os.ReadFile(parityFixture)
	if err != nil {
		t.Fatalf("read command parity fixture: %v", err)
	}
	var rows []parityRow
	for i, line := range strings.Split(string(raw), "\n") {
		if strings.HasPrefix(line, "#") || strings.TrimSpace(line) == "" {
			continue
		}
		cols := strings.Split(line, "\t")
		if len(cols) != 3 {
			t.Fatalf("line %d is malformed: %q", i+1, line)
		}
		rows = append(rows, parityRow{cols[0], cols[1], cols[2], i + 1})
	}
	if len(rows) < 200 {
		t.Fatalf("only %d parity rows loaded from %s", len(rows), parityFixture)
	}
	return rows
}

// TestCommandParityWithPythonEngine is the command-gate correctness gate.
// Every rung of the ladder and every normalisation quirk is compared against
// the frozen TSV snapshot of the deleted Python engine, not against a live
// generator.
func TestCommandParityWithPythonEngine(t *testing.T) {
	rows := loadParity(t)

	// HardRules is false so the allowlist ladder is compared in isolation,
	// matching the frozen snapshot's ALLOW_* rows. Git safety is compared
	// separately below against the GIT rows.
	allowGate := CommandGate{GlobalAllowedCommands: parityGlobalAllowed, HardRules: false}

	counts := map[string]int{}
	for _, row := range rows {
		counts[row.section]++
		switch row.section {
		case "NORM":
			if got := NormalizeAllowlistCommand(row.command); got != row.want {
				t.Errorf("line %d: NormalizeAllowlistCommand(%q) = %q, want %q",
					row.line, row.command, got, row.want)
			}
		case "ALLOW_TASK":
			got := allowGate.EvaluateCommand(row.command, parityTask())
			if string(got.Action) != row.want {
				t.Errorf("line %d: EvaluateCommand(%q, task) = %s (%s), want %s",
					row.line, row.command, got.Action, got.Rule, row.want)
			}
		case "ALLOW_NOTASK":
			got := allowGate.EvaluateCommand(row.command, nil)
			if string(got.Action) != row.want {
				t.Errorf("line %d: EvaluateCommand(%q, nil) = %s (%s), want %s",
					row.line, row.command, got.Action, got.Rule, row.want)
			}
		case "GIT":
			got := GitSafety(row.command)
			if string(got.Action) != row.want {
				t.Errorf("line %d: GitSafety(%q) = %s (%s), want %s",
					row.line, row.command, got.Action, got.Rule, row.want)
			}
		default:
			t.Fatalf("line %d: unknown section %q", row.line, row.section)
		}
	}

	for _, section := range []string{"NORM", "ALLOW_TASK", "ALLOW_NOTASK", "GIT"} {
		if counts[section] == 0 {
			t.Errorf("fixture contained no %s rows", section)
		}
	}
}

// TestGitSafetyRunsEvenWhenTheAllowlistWouldPass is the one deliberate
// divergence from the incumbent, and it only ever tightens.
//
// The Python engine exposes the allowlist and git safety as separate entry
// points, so a caller that invokes only `evaluate_command` gets no git safety
// at all — and a task listing "git *" in allowed_commands would sail a
// force-push straight through. The port folds safety into the single entry
// point.
func TestGitSafetyRunsEvenWhenTheAllowlistWouldPass(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *"}}
	gate := CommandGate{HardRules: true}

	forced := gate.EvaluateCommand("git push origin --force", permissive)
	if !forced.Blocked() || forced.Rule != RuleCommandForcePush {
		t.Fatalf("a force push must be denied even under `git *`, got %+v", forced)
	}
	if forced.Severity != Hard {
		t.Fatal("force push must be a hard rule; it can erase the evidence the gates reason about")
	}

	bypass := gate.EvaluateCommand("git commit --no-gpg-sign -m x", permissive)
	if !bypass.Blocked() || bypass.Rule != RuleCommandBypassFlag {
		t.Fatalf("a signing-bypass flag must be denied under `git *`, got %+v", bypass)
	}

	// An ordinary allowed git command still passes.
	ok := gate.EvaluateCommand("git status", permissive)
	if ok.Blocked() {
		t.Fatalf("git status should pass, got %+v", ok)
	}

	// Non-dry-run remote pushes are soft-denied under command.remote_push.
	for _, pushCmd := range []string{
		"git push",
		"git push origin feat/ok",
		"git push origin main",
		"git --no-pager push origin feat/ok",
	} {
		denied := gate.EvaluateCommand(pushCmd, permissive)
		if !denied.Blocked() || denied.Rule != RuleCommandRemotePush || denied.Severity != Soft {
			t.Fatalf("%q should be soft-denied under %s, got %+v", pushCmd, RuleCommandRemotePush, denied)
		}
		if !denied.Overridable() {
			t.Fatalf("%q should be overridable by a human grant", pushCmd)
		}
		if AgentGrantable(denied.Rule) {
			t.Fatalf("%s must not be agent-grantable", denied.Rule)
		}
	}

	// Dry-run pushes are permitted (and protected-branch dry-run pushes still warn).
	dryRun := gate.EvaluateCommand("git push --dry-run origin feat/ok", permissive)
	if dryRun.Blocked() {
		t.Fatalf("git push --dry-run should be permitted, got %+v", dryRun)
	}
	dryRunShort := gate.EvaluateCommand("git push -n origin feat/ok", permissive)
	if dryRunShort.Blocked() {
		t.Fatalf("git push -n should be permitted, got %+v", dryRunShort)
	}
	warned := gate.EvaluateCommand("git push origin main --dry-run", permissive)
	if warned.Action != Warn || warned.Rule != RuleCommandProtectedPush {
		t.Fatalf("a dry-run protected-branch push should warn, got %+v", warned)
	}
}

func TestEmptyCommandIsDeniedAndNotOverridable(t *testing.T) {
	d := CommandGate{HardRules: true}.EvaluateCommand("   ", nil)
	if !d.Blocked() || d.Rule != RuleCommandEmpty {
		t.Fatalf("expected an empty-command denial, got %+v", d)
	}
	if d.Overridable() {
		t.Fatal("there is nothing to grant for an empty command")
	}
}

func TestDisabledHardRulesIsRecordedOnCommandDecisions(t *testing.T) {
	d := CommandGate{HardRules: false}.EvaluateCommand("git status", nil)
	if len(d.Degraded) == 0 {
		t.Fatal("a decision made with hard rules off must record it")
	}
}

// TestRepoNamedDevCouncilIsNotRewritten guards the normalisation rule that only
// a bare dev binary, or one under bin/Scripts, collapses to "dev" — never a
// repository folder whose basename happens to match.
func TestRepoNamedDevCouncilIsNotRewritten(t *testing.T) {
	if got := NormalizeAllowlistCommand("DevCouncil/dev map"); got != "DevCouncil/dev map" {
		t.Fatalf("NormalizeAllowlistCommand rewrote a repo path: %q", got)
	}
	if got := NormalizeAllowlistCommand(".venv/bin/dev map"); got != "dev map" {
		t.Fatalf("a bin-directory dev binary should normalise, got %q", got)
	}
}

func TestSplitCommandChain(t *testing.T) {
	tests := []struct {
		input string
		want  []string
	}{
		{"git status", []string{"git status"}},
		{"cd repo && dev map", []string{"cd repo", "dev map"}},
		{"echo 'a && b' && ls -la", []string{"echo 'a && b'", "ls -la"}},
		{`echo "a || b" || true`, []string{`echo "a || b"`, "true"}},
		{"cmd1 ; cmd2 | cmd3", []string{"cmd1", "cmd2", "cmd3"}},
		{"", nil},
	}
	for _, tc := range tests {
		got := SplitCommandChain(tc.input)
		if len(got) != len(tc.want) {
			t.Errorf("SplitCommandChain(%q) = %v, want %v", tc.input, got, tc.want)
			continue
		}
		for i := range got {
			if got[i] != tc.want[i] {
				t.Errorf("SplitCommandChain(%q)[%d] = %q, want %q", tc.input, i, got[i], tc.want[i])
			}
		}
	}
}

func TestCompoundCommandChaining(t *testing.T) {
	gate := CommandGate{
		GlobalAllowedCommands: []string{"npm test"},
		HardRules:             true,
	}
	task := &dc.Task{
		ID:              "TASK-001",
		AllowedCommands: []string{"go test ./...", "git status"},
	}

	// Allowed chain: every clause matches something.
	if d := gate.EvaluateCommand("git status && go test ./...", task); d.Blocked() {
		t.Fatalf("git status && go test ./... should be allowed, got %+v", d)
	}

	// Denied chain: one unmatched clause denies the whole line.
	if d := gate.EvaluateCommand("git status && rm -rf /", task); !d.Blocked() {
		t.Fatalf("git status && rm -rf / must be denied, got %+v", d)
	}

	// A directory change denies the chain it leads, however ordinary the rest
	// of it looks. This clause used to be the test's *allowed* case, on the
	// reading that a cd cannot write; what it does is decide where the clauses
	// after it write. See RuleCommandDirectoryChange.
	if d := gate.EvaluateCommand("cd repo && go test ./...", task); !d.Blocked() || d.Rule != RuleCommandDirectoryChange {
		t.Fatalf("cd repo && go test ./... must be denied as a directory change, got %+v", d)
	}

	// Git safety denial in chain: git status && git push -f origin main
	if d := gate.EvaluateCommand("git status && git push -f origin main", task); !d.Blocked() || d.Rule != RuleCommandForcePush {
		t.Fatalf("git status && git push -f must be blocked by git safety, got %+v", d)
	}
}

// TestRemotePushDryRunIsReadFromThePushArguments pins that the dry-run
// exemption from command.remote_push comes from a --dry-run/-n option git
// itself would read, not from that text appearing anywhere in the line.
func TestRemotePushDryRunIsReadFromThePushArguments(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *"}}
	gate := CommandGate{HardRules: true}

	for _, pushCmd := range []string{
		"git push origin HEAD # --dry-run",
		"git push origin HEAD #-n",
		"git push -o 'ci -n skip' origin feat",
		`git push --push-option "x --dry-run" origin feat`,
		"git push -o -n origin feat",
		"git push --push-option -n origin feat",
		"git push --push-option=-n origin feat",
		"git push --push -n origin feat",
		"git push --repo -n origin feat",
		"git push --receive-pack -n origin feat",
		"git push --exec --dry-run origin feat",
		"git push -on origin feat",
		"git push --dry-run --no-dry-run origin feat",
		"git push --dry-run --no-dry origin feat",
		"git push --dry-run origin feat; git push origin feat",
		"git push origin feat -- --dry-run",
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush {
			t.Errorf("%q pushes for real and must be denied under %s, got %s (%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule)
		}
	}

	for _, pushCmd := range []string{
		"git push --dry-run origin feat",
		"git push -n origin feat",
		"git push origin feat --dry-run",
		"git push -vn origin feat",
		"git push -o ci.skip --dry-run origin feat",
		"git push --no-dry-run -n origin feat",
		"git push --dry-run origin feat && git push -n origin other",
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); d.Blocked() {
			t.Errorf("%q is a dry run and must not be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}
}

// TestHeldRemotePushDenialOutranksASubstitutionWarning pins that the held
// soft command.remote_push refusal for the clause's own push is returned ahead
// of a warning noted from inside a substitution. Only Deny blocks, so a
// warning reported first let the outer push run without a grant. What the
// gate could not read still outranks the held refusal.
func TestHeldRemotePushDenialOutranksASubstitutionWarning(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *"}}
	gate := CommandGate{HardRules: true}

	for _, pushCmd := range []string{
		"git push origin feat $(git push origin main --dry-run)",
		"git push origin feat $(git push origin main -n)",
		"git push origin feat `git push origin main --dry-run`",
		`git push origin feat "$(git push origin main --dry-run)"`,
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush || d.Severity != Soft {
			t.Errorf("%q pushes for real and must be soft-denied under %s, got %s (%s/%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule, d.Severity)
		}
	}

	if d := gate.EvaluateCommand("git push origin feat $(git push origin main --dry-run) <<EOF", permissive); !d.Blocked() || d.Rule != RuleCommandHeredoc {
		t.Errorf("an unreadable construct must still outrank the held remote-push denial, got %s (%s)", d.Action, d.Rule)
	}
}

// TestRemotePushDryRunIsNotReadFromASubstitution pins that a --dry-run or -n
// written inside a command substitution is an argument of the command in the
// span, not of the git push around it. The span is judged by its own gate
// call; the outer push is a real push and needs a grant.
func TestRemotePushDryRunIsNotReadFromASubstitution(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *", "echo *"}}
	gate := CommandGate{HardRules: true}

	for _, pushCmd := range []string{
		"git push origin feat $(git push --dry-run origin feat)",
		"git push origin feat $(git push -n origin feat)",
		"git push origin feat `git push --dry-run origin feat`",
		"git push origin feat `git push -n origin feat`",
		`git push origin feat "$(git push --dry-run origin feat)"`,
		"git push origin feat \"`git push -n origin feat`\"",
		"git push origin feat $(echo -n)",
		"git push origin feat `echo -n`",
		"git push origin feat$(echo -n)",
		"git push origin feat $(echo --dry-run x)",
		"git push origin feat $(echo -- --dry-run x)",
		"git push origin feat $(git push origin feat -- -n x)",
		"git push origin feat <(echo --dry-run x)",
		"git push origin feat $(( $(echo --dry-run x) ))",
		"git push origin feat '$(echo --dry-run x)'",
		// A dry-run push with a substituted word is not read as a dry run:
		// what the substitution prints is not in the line.
		"git push --dry-run origin $(echo feat)",
		`git push -n origin "$(echo feat)"`,
		"git push origin `echo feat` --dry-run",
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush || d.Severity != Soft {
			t.Errorf("%q pushes for real and must be soft-denied under %s, got %s (%s/%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule, d.Severity)
		}
	}

	for _, pushCmd := range []string{
		"git push --dry-run origin feat",
		"git push -n origin feat",
		"git push origin feat --dry-run 2>&1",
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); d.Blocked() {
			t.Errorf("%q is a dry run and must not be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}
}

// TestRemotePushDryRunReadsPastADescriptorRedirection pins that the `&` of a
// descriptor redirection (`2>&1`, `>&2`, `<&3`, `>&-`) and of bash's `&>f`
// does not end the push command: the words after it are still git push
// arguments, so a --no-dry-run there cancels the dry run. `&&`, `|&` and a
// background `&` still end it.
func TestRemotePushDryRunReadsPastADescriptorRedirection(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *", "echo *"}}
	gate := CommandGate{HardRules: true}

	for _, pushCmd := range []string{
		"git push -n origin feat 2>&1 --no-dry-run",
		"git push -n origin feat >&2 --no-dry-run",
		"git push -n origin feat &>/dev/null --no-dry-run",
		"git push -n origin feat &>>log --no-dry-run",
		"git push -n origin feat &> /dev/null --no-dry-run",
		"git push -n origin feat 2>&- --no-dry-run",
		"git push -n origin feat 1>&2 2>&1 --no-dry-run",
		"git push -n origin feat >&2 --no-dry",
		"git push -n origin feat & git push origin feat",
		"git push -n origin feat 2>&1 & git push origin feat",
		"git push -n origin feat 2>&1 && git push origin feat",
		"git push -n origin feat |& git push origin feat",
		"git push -n origin feat &>/dev/null & git push origin feat",
		"git push origin feat &>/dev/null -n",
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush || d.Severity != Soft {
			t.Errorf("%q pushes for real and must be soft-denied under %s, got %s (%s/%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule, d.Severity)
		}
	}

	// A -n or --dry-run after a descriptor redirection is not credited: the
	// line must also be a dry run when cut at every `&`, as this scan read it
	// before, so nothing it refused then is excused now.
	for _, pushCmd := range []string{
		"git push origin feat 2>&1 -n",
		"git push origin feat >&2 --dry-run",
		"git push origin feat &>/dev/null --dry-run",
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush {
			t.Errorf("%q must stay denied under %s, got %s (%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule)
		}
	}

	// Refused by another rung before the push rule; pinned so it stays refused.
	if d := gate.EvaluateCommand("git push -n origin feat <&3 --no-dry-run", permissive); !d.Blocked() {
		t.Errorf("a push past <&3 must stay denied, got %s (%s)", d.Action, d.Rule)
	}

	for _, pushCmd := range []string{
		"git push -n origin feat 2>&1",
		"git push -n origin feat >&2",
		"git push -n origin feat 2>&1 -v",
		"git push -n origin feat 1>&2 2>&1",
		"git push -n origin feat &>/dev/null",
		"git push -n origin feat 2>&1 && git push --dry-run origin other",
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); d.Blocked() {
			t.Errorf("%q is a dry run and must not be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}
}

// TestRemotePushDryRunNeedsEveryPushWordLiteral pins that the dry-run
// exemption from command.remote_push holds only for a push whose every word
// is literal. A word the shell can change hands git text that is not in the
// line: `$(echo --no-dry-run)` cancels the dry run, `-$(echo o)n` is -on,
// `{--no-dry-run,x}` is two words, `~-` is $OLDPWD. Each of these may push
// for real and needs a grant.
func TestRemotePushDryRunNeedsEveryPushWordLiteral(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *", "echo *"}}
	gate := CommandGate{HardRules: true}

	for _, pushCmd := range []string{
		"git push -n origin feat $(echo --no-dry-run )",
		"git push -n origin feat $(echo --no-dry-run)",
		"git push -n origin feat `echo --no-dry-run`",
		`git push -n origin feat "$(echo --no-dry-run)"`,
		"git push -$(echo o)n origin feat",
		"git push -n$(echo) origin feat",
		"git push -n origin feat <(echo x)",
		"git push -n origin feat $x",
		`git push -n origin feat "$x"`,
		"git push -n origin feat ${x}",
		"git push -n origin feat ${x:-'--no-dry-run'}",
		"git push -n origin feat $((1))",
		"git push -n origin feat $[1]",
		`git push -n origin feat $"--no-dry-run"`,
		"git push -n origin feat {--no-dry-run,x}",
		"git push -n origin {feat,--no-dry-run}",
		"git push -n origin feat{1..3}",
		"git push -n origin feat --no-dry-ru?",
		"git push -n origin feat --no-dry-r*",
		"git push -n origin feat [-]-no-dry-run",
		"git push -n origin feat ~-",
		"git push -n origin feat ~+",
		"git push -n origin feat && git push -n origin $x",
		"git status; git push -n origin $(echo feat)",
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush || d.Severity != Soft {
			t.Errorf("%q may push for real and must be soft-denied under %s, got %s (%s/%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule, d.Severity)
		}
	}

	// Already refused before the literal-word rule; pinned so it cannot
	// open them. A backslash escape is decoded as sh decodes it, and a
	// prefix git expands to --no-dry-run cancels the dry run; a prefix of
	// --dry-run is not read as one, which refuses a push git would dry-run.
	for _, pushCmd := range []string{
		"git push -n origin feat $'--no-dry-run'",
		`git push -n origin feat \-\-no-dry-run`,
		`git push -n origin feat --no-dry-ru\n`,
		`git push -n origin feat "--no-dry-run"`,
		"git push -n origin feat --no-dry-r",
		"git push -n origin feat --no-dr",
		"git push -n origin feat --no-d",
		"git push --dry-ru origin feat",
		"git push --dr origin feat",
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush {
			t.Errorf("%q may push for real and must be denied under %s, got %s (%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule)
		}
	}

	for _, pushCmd := range []string{
		"git push --dry-run",
		"git push -n",
		"git push -n origin feat",
		"git push --dry-run origin 'refs/heads/x'",
		"git push -n origin feat 2>&1",
		`git push -n origin "feat"`,
		`git push -n origin "a b"`,
		`git push \-n origin feat`,
		"git push --dry-run origin feat && git push -n origin other",
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); d.Blocked() {
			t.Errorf("%q is a dry run and must not be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}

	// gitSafety also reads the line with its quotes removed (a deny-only
	// extra reading), and on that reading a quoted glob, `$` or `~` is live,
	// so these dry runs are refused too. Pinned so the over-refusal is
	// visible rather than silent.
	for _, pushCmd := range []string{
		"git push -n origin 'feat*'",
		`git push -n origin feat\*`,
		"git push -n origin 'x$y'",
		"git push -n origin feat -- '~-'",
		"git push -n origin feat >(cat)",
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); !d.Blocked() {
			t.Errorf("%q must be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}
}

// TestCommandSegmentsKeepADescriptorRedirectionInItsCommand pins the
// segmentation itself: a redirection operator that holds `&` or `|` stays
// in its command, while `;`, `&&`, `||`, `|`, `|&` and a background `&`
// separate commands. `&>` separates in sh's reading and not in bash's.
func TestCommandSegmentsKeepADescriptorRedirectionInItsCommand(t *testing.T) {
	nonEmpty := func(segs []string) []string {
		var out []string
		for _, s := range segs {
			if strings.TrimSpace(s) != "" {
				out = append(out, strings.TrimSpace(s))
			}
		}
		return out
	}
	for _, tc := range []struct {
		in       string
		sh, bash []string
	}{
		{"a 2>&1 b", []string{"a 2>&1 b"}, []string{"a 2>&1 b"}},
		{"a >&2 b", []string{"a >&2 b"}, []string{"a >&2 b"}},
		{"a <&3 b", []string{"a <&3 b"}, []string{"a <&3 b"}},
		{"a 2>&- b", []string{"a 2>&- b"}, []string{"a 2>&- b"}},
		{"a >| f b", []string{"a >| f b"}, []string{"a >| f b"}},
		{"a &>f b", []string{"a", ">f b"}, []string{"a &>f b"}},
		{"a &>>f b", []string{"a", ">>f b"}, []string{"a &>>f b"}},
		{"a &&>f b", []string{"a", ">f b"}, []string{"a", ">f b"}},
		{"a 2>&1 && b", []string{"a 2>&1", "b"}, []string{"a 2>&1", "b"}},
		{"a 2>&1 & b", []string{"a 2>&1", "b"}, []string{"a 2>&1", "b"}},
		{"a 2>&1&b", []string{"a 2>&1", "b"}, []string{"a 2>&1", "b"}},
		{"a |& b", []string{"a", "b"}, []string{"a", "b"}},
		{"a | b; c", []string{"a", "b", "c"}, []string{"a", "b", "c"}},
		{`a \>& b`, []string{`a \>`, "b"}, []string{`a \>`, "b"}},
		{`a ">"& b`, []string{`a ">"`, "b"}, []string{`a ">"`, "b"}},
		{`a '2>&1' b`, []string{`a '2>&1' b`}, []string{`a '2>&1' b`}},
	} {
		if got := nonEmpty(commandSegments(tc.in)); !reflect.DeepEqual(got, tc.sh) {
			t.Errorf("commandSegments(%q) = %q, want %q", tc.in, got, tc.sh)
		}
		if got := nonEmpty(bashCommandSegments(tc.in)); !reflect.DeepEqual(got, tc.bash) {
			t.Errorf("bashCommandSegments(%q) = %q, want %q", tc.in, got, tc.bash)
		}
	}
	if got := nonEmpty(operatorSegments("a 2>&1 b &>f c >| d")); !reflect.DeepEqual(got, []string{"a 2>", "1 b", ">f c >", "d"}) {
		t.Errorf("operatorSegments must cut at every & and |, got %q", got)
	}
}

// TestRemotePushDryRunIsNotReadFromAnExpansionOrARedirect pins that a -n or
// --dry-run counts only as a plain literal argument of the git push itself.
// Text inside $[ … ] or ${ … } is not an argument git is handed — `$[ -n ]`
// is 0 and `${x:+ -n}` is empty while x is unset — and the target of a
// redirection operator is a file the shell opens, so `<> -n` hands git no -n.
// Each of these pushes for real and needs a grant.
func TestRemotePushDryRunIsNotReadFromAnExpansionOrARedirect(t *testing.T) {
	permissive := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"git *"}}
	gate := CommandGate{HardRules: true}

	for _, pushCmd := range []string{
		"git push origin feat $[ -n ]",
		"git push origin feat $[-n]",
		"git push origin feat $[ 1 + a[ -n ] ]",
		`git push origin feat "$[ -n ]"`,
		"git push origin feat ${x:+ -n}",
		"git push origin feat ${x:+ --dry-run}",
		`git push origin feat "${x:+ -n}"`,
		"git push origin feat ${x:+${y:- -n}}",
		`git push origin feat ${x:-"}" -n}`,
		"git push origin feat ${x:-$[ -n ]}",
		"git push origin feat ${x:+ -n",
		"git push origin feat $[ -n",
		"git push origin feat <> -n",
		"git push origin feat <>-n",
		"git push origin feat < -n",
		"git push origin feat 0<> -n",
		"git push origin feat 3<> -n",
		"git push origin feat {fd}<> -n",
		"git push origin feat -v< -n",
		"git push -o <> -n feat",
		"git push origin feat <> --dry-run",
		"git push origin feat -n$x",
		"git push origin feat -[n]",
		// A dry-run push with an expanded word is not read as a dry run.
		"git push -n origin ${BRANCH}",
		`git push --dry-run origin "${BRANCH}"`,
		"git push -n origin feat${x:+-n}",
		`git push origin ${x:-"}"} -n`,
	} {
		d := gate.EvaluateCommand(pushCmd, permissive)
		if !d.Blocked() || d.Rule != RuleCommandRemotePush || d.Severity != Soft {
			t.Errorf("%q pushes for real and must be soft-denied under %s, got %s (%s/%s)", pushCmd, RuleCommandRemotePush, d.Action, d.Rule, d.Severity)
		}
	}

	// Already refused by another rung; pinned so the fix cannot open them.
	for _, pushCmd := range []string{
		"git push origin feat <<< -n",
		"git push origin feat > -n",
		"git push origin feat 2> -n",
		"git push origin feat >> -n",
		"git push origin feat >| -n",
		"git push origin feat &> -n",
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); !d.Blocked() {
			t.Errorf("%q pushes for real and must be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}

	for _, pushCmd := range []string{
		"git push --dry-run origin feat",
		"git push -n origin feat",
		`git push origin feat "-n"`,
		"git push origin feat '--dry-run'",
		`git push -n origin "feat"`,
	} {
		if d := gate.EvaluateCommand(pushCmd, permissive); d.Blocked() {
			t.Errorf("%q is a dry run and must not be denied, got %s (%s)", pushCmd, d.Action, d.Rule)
		}
	}
}
