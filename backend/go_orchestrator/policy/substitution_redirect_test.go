package policy

import (
	"strings"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// --- defect 2: redirections hidden inside command substitutions --------------
//
// RedirectTargets stepped over $( … ) spans wholesale. The contents of a
// substitution are recursed through policy.CommandGate.evaluate, and that
// ladder has no redirect rung of its own — the rung sits above it, in the
// caller of RedirectTargets — so a redirect inside a substitution was a write
// nothing ever judged:
//
//	echo $(git diff > ~/.ssh/authorized_keys)   allowed
//	git diff > ~/.ssh/authorized_keys           denied, hard
//
// Backticks and <( … ) happened to be caught, but only because the scanner did
// not recognise them at all and stumbled onto the `>` inside. That is not a
// property anyone can rely on: it breaks the moment the scanner learns about
// either construct. All four forms are now descended into deliberately.

func TestRedirectInsideSubstitutionIsFound(t *testing.T) {
	t.Setenv("HOME", "/home/agent")
	t.Setenv("USERPROFILE", "/home/agent") // what os.UserHomeDir reads on Windows
	tests := []struct {
		command string
		targets []string
		opaque  bool
	}{
		// The reported bypass and its control must agree. The tilde resolves
		// (expandBindings), so both name the file the write gate then refuses
		// as outside the root.
		{`echo $(git diff > ~/.ssh/authorized_keys)`, []string{"/home/agent/.ssh/authorized_keys"}, false},
		{`git diff > ~/.ssh/authorized_keys`, []string{"/home/agent/.ssh/authorized_keys"}, false},

		// A literal target inside a substitution is named, not swallowed.
		{`echo $(git diff > out.patch)`, []string{"out.patch"}, false},
		{"echo `git diff > out.patch`", []string{"out.patch"}, false},
		{`diff <(sort a > out.patch) b`, []string{"out.patch"}, false},
		// tee also writes its own file operand, f: a write through an
		// argument, which the rung judges alongside the redirect inside the
		// span. The >( … ) word itself is a /dev/fd pipe, not a file.
		{`tee >(gzip > out.gz) f`, []string{"out.gz", "f"}, false},

		// Live inside double quotes too — sh executes the substitution there.
		{`echo "$(git diff > out.patch)"`, []string{"out.patch"}, false},
		{`echo "$(git diff > ~/.ssh/authorized_keys)"`, []string{"/home/agent/.ssh/authorized_keys"}, false},
		{`echo "$(git diff > $(pick))"`, nil, true},

		// Data inside single quotes: nothing executes, nothing is written.
		{`echo '$(git diff > out.patch)'`, nil, false},

		// Nested, and combined with a redirect on the outer line.
		{`echo $(echo $(git diff > inner.patch)) > outer.patch`,
			[]string{"inner.patch", "outer.patch"}, false},

		// Arithmetic is not a substitution and carries no redirect.
		{`echo $(( 1 << 4 ))`, nil, false},

		// Unaffected existing behaviour.
		{`git diff > patch.diff`, []string{"patch.diff"}, false},
		{`echo hi`, nil, false},
	}
	for _, tc := range tests {
		targets, opaque, err := RedirectTargets(tc.command)
		if err != nil {
			t.Errorf("RedirectTargets(%q): unexpected error %v", tc.command, err)
			continue
		}
		if opaque != tc.opaque {
			t.Errorf("RedirectTargets(%q): opaque=%v, want %v", tc.command, opaque, tc.opaque)
		}
		if strings.Join(targets, "|") != strings.Join(tc.targets, "|") {
			t.Errorf("RedirectTargets(%q) = %v, want %v; a write inside a substitution "+
				"is a write nothing above this package can judge", tc.command, targets, tc.targets)
		}
	}
}

// TestSubstitutionRedirectAgreesWithTheSameRedirectAlone is the property the
// two decisions have to satisfy, stated without reference to any particular
// path: wrapping a redirect in a substitution must not change what the gate
// knows about it. A bypass is exactly a disagreement here.
func TestSubstitutionRedirectAgreesWithTheSameRedirectAlone(t *testing.T) {
	inner := []string{
		`git diff > ~/.ssh/authorized_keys`,
		`git diff > $HOME/.ssh/authorized_keys`,
		`git diff > out.patch`,
		`git diff >> out.patch`,
		`git diff 2> err.log`,
	}
	wrappers := []string{
		`echo $(%s)`,
		"echo `%s`",
		`echo "$(%s)"`,
		`diff <(%s) b`,
		// The operand beside the span is a stream so that the only write in
		// the wrapper is the one under test: with a file there, tee writes
		// that file too, and the wrapped line rightly reports one more write
		// than the bare one.
		`tee >(%s) /dev/null`,
		`echo $(echo $(%s))`,
	}
	for _, in := range inner {
		bare, bareOpaque, err := RedirectTargets(in)
		if err != nil {
			t.Fatalf("RedirectTargets(%q): %v", in, err)
		}
		for _, w := range wrappers {
			wrapped := strings.Replace(w, "%s", in, 1)
			got, gotOpaque, err := RedirectTargets(wrapped)
			if err != nil {
				t.Errorf("RedirectTargets(%q): unexpected error %v", wrapped, err)
				continue
			}
			if gotOpaque != bareOpaque || strings.Join(got, "|") != strings.Join(bare, "|") {
				t.Errorf("wrapping changed what the gate sees:\n  %q -> %v opaque=%v\n  %q -> %v opaque=%v",
					in, bare, bareOpaque, wrapped, got, gotOpaque)
			}
		}
	}
}

// TestSubstitutionScanFailsClosed pins the refusal direction. A substitution
// the scanner cannot bound, or one nested past the analysis limit, must produce
// an error the caller has to handle — never an empty target list, which reads
// identically to "this command writes nothing".
func TestSubstitutionScanFailsClosed(t *testing.T) {
	for _, cmd := range []string{
		`echo $(git diff > out.patch`,
		"echo `git diff > out.patch",
		`echo $(echo $(git diff > out.patch)`,
		`diff <(sort a b`,
	} {
		if _, _, err := RedirectTargets(cmd); err == nil {
			t.Errorf("RedirectTargets(%q) returned no error; an unbounded span must refuse", cmd)
		}
	}

	// Nesting past the limit must refuse rather than recurse forever or return
	// a silently short list. It refuses as *opacity* rather than as an error,
	// which this asserted until the two spellings were unified: an unterminated
	// span is a malformed command line the caller should hear about, while a
	// span nested too deep is the same statement the flag already carries for
	// `> $VAR` — "there may be a write here I did not resolve". Opacity is also
	// the stronger of the two, because it becomes a recorded denial the run log
	// counts instead of an error that unwinds past the decision.
	deep := "git diff > out.patch"
	for i := 0; i <= maxSubstitutionDepth+1; i++ {
		deep = "echo $(" + deep + ")"
	}
	targets, opaque, err := RedirectTargets(deep)
	if err != nil {
		t.Fatalf("RedirectTargets(deep): %v", err)
	}
	if !opaque {
		t.Errorf("a substitution nested past the analysis limit reported targets=%v and no opacity; "+
			"an unsearched span must never read as a command that writes nothing", targets)
	}

	// That this opacity arrives at the caller as a hard refusal is asserted
	// where the rung actually runs — gate.TestAnOpaqueRedirectRefusalIsCounted
	// pins that an unenumerable target is refused and recorded — because policy cannot import gate.
}

// --- defect 3: normalisation laundering a path that is not this repo's CLI ---
//
// NormalizeAllowlistCommand rewrote any token whose basename folded to "dev"
// under a parent folding to "bin" or "scripts". Matching then ran on the
// rewritten string while sh ran the original, so an attacker-chosen binary
// inherited every `dev …` allowlist entry.

func TestNormalizationDoesNotLaunderForeignPaths(t *testing.T) {
	// Each of these once normalised to a bare "dev" and was allowed.
	launderers := []string{
		"/tmp/attacker/bin/dev map",
		// An absolute path at the virtualenv layout is the same laundering in
		// a more convincing costume: /tmp/attacker/.venv/bin/dev is shaped
		// exactly like a project venv install, and only containment in the
		// working tree tells the two apart. This entry point has no tree to
		// compare against, so it attributes no absolute path to one. The
		// rooted form is NormalizeAllowlistCommandInRoot, and it still accepts
		// the repository's own — see TestAnAbsoluteVenvDevInsideTheRootIsStillThisReposCLI.
		"/abs/path/.venv/bin/dev map",
		"../../../../tmp/attacker/bin/dev map",
		"attacker/scripts/dev run-cmd anything",
		"/tmp/x/bin/DEV map",
		"/tmp/x/BIN/dev map",
		`attacker\bin\dev map`,
		`..\..\tmp\attacker\bin\dev map`,
		"/tmp/attacker/scripts/devcouncil map",
		"a/b/bin/dev map",
		"./../bin/dev map",
		"/bin/dev map",
		"/tmp/attacker/bin/DevCouncil map",
	}
	gate := CommandGate{HardRules: true}
	for _, cmd := range launderers {
		if got := NormalizeAllowlistCommand(cmd); got != collapseSpaces(cmd) {
			t.Errorf("NormalizeAllowlistCommand(%q) = %q; a foreign path was rewritten "+
				"into this repo's dev CLI", cmd, got)
		}
		if d := gate.EvaluateCommand(cmd, nil); d.Action != Deny {
			t.Errorf("EvaluateCommand(%q, nil) = %v (%s); the allowlist was reached through "+
				"a laundered path", cmd, d.Action, d.Reason)
		}
	}
}

// TestNormalizationStillAcceptsThisReposDevCLI is the other half: the fix must
// not simply stop normalising, or every hook-installed `.venv/bin/dev` breaks.
// These are the forms the parity fixture pins as this repo's own.
func TestNormalizationStillAcceptsThisReposDevCLI(t *testing.T) {
	accepted := map[string]string{
		"dev status":                 "dev status",
		"devcouncil status":          "dev status",
		".venv/bin/dev map":          "dev map",
		"./scripts/dev map":          "dev map",
		"scripts/dev map":            "dev map",
		"bin/dev map":                "dev map",
		"venv/bin/dev map":           "dev map",
		".venv/Scripts/dev.exe map":  "dev map",
		"uv run --project . dev map": "uv run dev map",
		"DevCouncil/dev map":         "DevCouncil/dev map",
	}
	for cmd, want := range accepted {
		if got := NormalizeAllowlistCommand(cmd); got != want {
			t.Errorf("NormalizeAllowlistCommand(%q) = %q, want %q", cmd, got, want)
		}
	}
}

// TestNormalizationCannotBeReachedThroughAnEscapedChain ties the two fixed
// rungs together. The splitter now judges each part on its own, so a laundered
// dev path chained behind an escape gets its own verdict rather than riding on
// the allowlisted command in front of it.
func TestNormalizationCannotBeReachedThroughAnEscapedChain(t *testing.T) {
	gate := CommandGate{HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"echo *"}}
	for _, cmd := range []string{
		`echo \' ; /tmp/attacker/bin/dev status`,
		`echo $'\'' && attacker/scripts/dev run-cmd anything`,
		`echo ok | /tmp/x/bin/DEV status`,
	} {
		if d := gate.EvaluateCommand(cmd, task); d.Action != Deny {
			t.Errorf("EvaluateCommand(%q) = %v (%s), want deny", cmd, d.Action, d.Reason)
		}
	}
}

// TestAmpersandRedirectParsesFileTargetsAndDescriptorDups ensures >& only
// skips descriptor duplications/closes (digits, '-', or digits followed by '-')
// and treats all other >& words as file redirect targets or opaque writes.
func TestAmpersandRedirectParsesFileTargetsAndDescriptorDups(t *testing.T) {
	tests := []struct {
		command string
		targets []string
		opaque  bool
		wantErr bool
	}{
		// File targets redirected via >& in bash/zsh.
		{`echo pwned >&.env`, []string{".env"}, false, false},
		{`echo pwned >& .env`, []string{".env"}, false, false},
		{`echo pwned >&1.env`, []string{"1.env"}, false, false},
		{`echo pwned >&-out.txt`, []string{"-out.txt"}, false, false},
		{`echo pwned >&1-out.txt`, []string{"1-out.txt"}, false, false},
		{`echo pwned >&".env"`, []string{".env"}, false, false},
		{`echo pwned >&$TARGET`, []string{"$TARGET"}, false, false},
		{`echo pwned >&$(pick)`, nil, true, false},
		{`echo pwned >&${TARGET:-.env}`, nil, true, false},
		{`echo pwned >&`, nil, false, true},

		// Valid descriptor duplications and closes must remain non-file redirects.
		{`echo ok 2>&1`, nil, false, false},
		{`echo ok >&2`, nil, false, false},
		{`echo ok 2>&-`, nil, false, false},
		{`echo ok >&-`, nil, false, false},
		{`echo ok 2>&1-`, nil, false, false},
		{`echo ok 2>& 1`, nil, false, false},
		{`echo ok 2>&1; echo done`, nil, false, false},
		{`echo $(echo ok 2>&1)`, nil, false, false},
	}
	for _, tc := range tests {
		targets, opaque, err := RedirectTargets(tc.command)
		if tc.wantErr {
			if err == nil {
				t.Errorf("RedirectTargets(%q) = %v opaque=%v, want error", tc.command, targets, opaque)
			}
			continue
		}
		if err != nil {
			t.Errorf("RedirectTargets(%q): unexpected error %v", tc.command, err)
			continue
		}
		if opaque != tc.opaque {
			t.Errorf("RedirectTargets(%q): opaque=%v, want %v", tc.command, opaque, tc.opaque)
		}
		if strings.Join(targets, "|") != strings.Join(tc.targets, "|") {
			t.Errorf("RedirectTargets(%q) = %v, want %v", tc.command, targets, tc.targets)
		}
	}
}

// TestParenAndArithmeticScannersHonourEscapesCommentsAndNestedQuotes pins that
// scanParenSpan and scanArithmetic do not close early on escaped quotes,
// unquoted # comments, or nested double-quoted substitutions.
func TestParenAndArithmeticScannersHonourEscapesCommentsAndNestedQuotes(t *testing.T) {
	gate := CommandGate{GlobalAllowedCommands: []string{"echo *", "echo"}, HardRules: true}
	task := &dc.Task{ID: "TASK-001", AllowedCommands: []string{"echo *"}}

	// Each of these hides a denied command (`mkdir OWNED`) or redirect (`.env`)
	// past an escaped quote, comment, or nested double-quoted substitution.
	denied := []string{
		`echo $(echo "\")"; mkdir OWNED)`,
		`echo $(echo \'; mkdir OWNED)`,
		"echo $(echo hi # )\nmkdir OWNED)",
		"echo $(#)\nmkdir OWNED)",
		`echo $(echo "$(echo '"')"; mkdir OWNED)`,
		`echo $(( $(echo "\")"; mkdir OWNED)0 ))`,
		"echo $(( $(echo hi # )\nmkdir OWNED)0 ))",
	}
	for _, cmd := range denied {
		if d := gate.EvaluateCommand(cmd, task); d.Action != Deny {
			t.Errorf("EvaluateCommand(%q) = %v (%s), want deny", cmd, d.Action, d.Reason)
		}
	}

	// Redirects hidden behind escaped quotes or comments inside $(...) / $((...))
	// must still be discovered by RedirectTargets.
	redirectTests := []struct {
		cmd    string
		target string
	}{
		{`echo $(echo "\")"; echo x > .env)`, ".env"},
		{"echo $(echo hi # )\necho x > .env)", ".env"},
		{`echo $(( $(echo "\")"; echo x > .env)0 ))`, ".env"},
	}
	for _, tc := range redirectTests {
		targets, opaque, err := RedirectTargets(tc.cmd)
		if err != nil {
			t.Errorf("RedirectTargets(%q): unexpected error %v", tc.cmd, err)
			continue
		}
		if opaque || len(targets) != 1 || targets[0] != tc.target {
			t.Errorf("RedirectTargets(%q) = %v opaque=%v, want [%s]", tc.cmd, targets, opaque, tc.target)
		}
	}

	// '#' inside a word (not at a word boundary) must NOT start a comment and
	// swallow the closing parenthesis.
	allowed := []string{
		`echo $(echo foo#bar)`,
		`echo $(( 16#ff ))`,
		`echo $(echo ${#HOME})`,
	}
	for _, cmd := range allowed {
		if d := gate.EvaluateCommand(cmd, task); d.Action == Deny {
			t.Errorf("EvaluateCommand(%q) = deny (%s), want allow", cmd, d.Reason)
		}
	}
}

func TestEscapedParenAndQuotesInsideSubstitutionReportRedirects(t *testing.T) {
	t.Setenv("HOME", "/home/agent")
	t.Setenv("USERPROFILE", "/home/agent")

	tests := []struct {
		command string
		targets []string
	}{
		// Escaped \) inside $(...) and "$(...)" must not terminate scanParenSpan early.
		{`echo "$(echo \); git diff > ~/.ssh/authorized_keys)"`, []string{"/home/agent/.ssh/authorized_keys"}},
		{`echo $(echo \); git diff > out.patch)`, []string{"out.patch"}},
		// Escaped \" inside "..." inside $(...) must not close the double quote early.
		{`echo "$(echo "a\")"; git diff > ~/.ssh/authorized_keys)"`, []string{"/home/agent/.ssh/authorized_keys"}},
		// ANSI-C $'\'' inside $(...) must not leave quotes unbalanced.
		{`echo "$(echo $'\''; git diff > out.patch)"`, []string{"out.patch"}},
		// Escaped \) and \" inside $(( ... )) must not end scanArithmetic early.
		{`echo "$(( $(echo \); git diff > out.patch) + 0 ))"`, []string{"out.patch"}},
		{`echo "$(( $(echo "a\")"; git diff > out.patch) + 0 ))"`, []string{"out.patch"}},
		// Process substitution with escaped \) inside <(...).
		{`cat <(echo \); git diff > out.patch)`, []string{"out.patch"}},
	}
	for _, tc := range tests {
		targets, opaque, err := RedirectTargets(tc.command)
		if err != nil {
			t.Errorf("RedirectTargets(%q): unexpected error %v", tc.command, err)
			continue
		}
		if opaque {
			t.Errorf("RedirectTargets(%q): unexpected opaque=true (targets=%v)", tc.command, targets)
		}
		if strings.Join(targets, "|") != strings.Join(tc.targets, "|") {
			t.Errorf("RedirectTargets(%q) = %v, want %v", tc.command, targets, tc.targets)
		}
	}

	// Trailing backslashes and unterminated $'...' inside substitutions must fail closed without panicking.
	for _, cmd := range []string{
		`echo $(echo \`,
		`echo $(echo $'unterminated)`,
		`echo $(( $(echo \`,
		`echo $(( $(echo $'unterminated) ))`,
	} {
		if _, _, err := RedirectTargets(cmd); err == nil {
			t.Errorf("RedirectTargets(%q) returned nil error, want fail-closed error", cmd)
		}
	}
}
