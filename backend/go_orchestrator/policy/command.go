package policy

import (
	"errors"
	"fmt"
	"path"
	"regexp"
	"strings"
	"unicode"
	"unicode/utf8"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
)

// Git-safety patterns, ported from DevCouncil. Compiled once: they are checked
// on every shell command the harness runs.
var (
	// Each one starts with the literal `git` (gitSafetyVariant relies on it).
	hardResetProtectedRe   = regexp.MustCompile(`\bgit\s+reset\s+--hard\s+(origin/)?(main|master)\b`)
	forcePushFlagRe        = regexp.MustCompile(`\bgit\s+push\b.*(\s--force(-with-lease)?\b|\s-f\b)`)
	forcePushPlusRefspecRe = regexp.MustCompile(`\bgit\s+push\s+\S+\s+\+\S`)
	remotePushRe           = regexp.MustCompile(`\bgit\s+push\b`)
	protectedBranchPushRe  = regexp.MustCompile(`\bgit\s+push\s+\S+\s+((head:)?(main|master)|(main|master):\S+)\b`)

	uvRunDirFlagRe = regexp.MustCompile(`^(uv\s+run)((?:\s+(?:--project|--directory|-p)\s+\S+)+)(\s+.+)$`)
	// A directory change at the head of a clause, including inside a subshell
	// or group — `(cd ..; echo x > f)` moves where f lands just as surely, and
	// was missed while the rung only matched the clause's first word — and when
	// spelled through `builtin` or `command`.
	cdSegmentRe = regexp.MustCompile(`^(?:[({]\s*)*(?:(?:builtin|command)\s+)?(?:cd|pushd|popd)(?:\s|$|[;)}])`)
	// Trailing shell redirections break glob matching against patterns like
	// "dev map *". Stripped for matching only, in a loop, so the pattern itself
	// stays single-clause and cannot backtrack pathologically.
	redirectTailRe = regexp.MustCompile(`(?: \d*(?:>>|>\||>|<|&>|&>>) ?\S+| \d*>&\d+)$`)
)

// devBinaries are the executable names normalised back to a bare "dev", so a
// hook-installed ".venv/bin/dev map" still matches the "dev map" allowlist
// entry instead of failing closed.
var devBinaries = map[string]bool{
	"dev":            true,
	"dev.exe":        true,
	"devc":           true,
	"devc.exe":       true,
	"devcouncil":     true,
	"devcouncil.exe": true,
}

// NoTaskAllowedCommands run without any lease: read-only orientation.
//
// Every `dev` entry names a command the host binary dispatches, held there by
// TestPolicyNamesOnlyLiveCommands in cmd/devcouncil. This list used to allow
// `dev status`, `dev tasks`, `dev approve`, `dev checkout`, `dev next-task` and
// `dev doctor`, each also spelled `uv run dev …`: the Python CLI's commands,
// every one of which exits 2 on the Go host, and a `uv` entry point that no
// longer exists. A lease is acquired through the devcouncil_checkout_task MCP
// tool (or the harness's own checkout), never through an allowlisted shell
// command; see the dev tool entries below for why.
var NoTaskAllowedCommands = []string{
	"git status", "git diff", "git diff *",
	"echo", "echo *", "true", ":",
	// Orientation, and here rather than in LeaseLifecycleAllowedCommands
	// because the no-lease denial below names it as the remedy. A message
	// that points at `dev map` while the list holding it sits behind the lease
	// check is a message that cannot be followed.
	"dev map", "dev map *",
	// The shell fallback for the read-only MCP tools: finding work and the
	// inspections. Named tool by tool, never `dev tool call *`: renewing,
	// releasing and verifying a lease are a holder's, and sit in the list
	// below.
	//
	// devcouncil_checkout_task is deliberately absent, from both lists. The
	// harnesses that enforce this gate (Manvi's exec tool passes a nil task
	// when its session holds no lease) offer their own checkout, which takes
	// no force and no caller-chosen client id. Admitting the shell spelling
	// here would hand a no-lease agent both: revoking another agent's lease,
	// and the live token of any client id it can guess. Where no gate runs —
	// an interactive host, whose hooks are retired — the shell checkout works
	// anyway.
	"dev tool list", "dev tool list *",
	"dev tool call devcouncil_next_task", "dev tool call devcouncil_next_task *",
	"dev tool call devcouncil_get_diff", "dev tool call devcouncil_get_diff *",
	"dev tool call devcouncil_get_gaps *",
	"dev tool call devcouncil_policy_check_write *",
}

// noLeaseRemedy is the reason a shell command is refused for want of a lease.
// Every command it names must be one the allowlist above admits and the host
// dispatches; the host's tests read it back from a real decision.
const noLeaseRemedy = "Shell commands require an active task lease. Acquire one with the " +
	"`devcouncil_checkout_task` tool, or use the allowlisted read-only orientation " +
	"commands (`git status`, `git diff`, `dev map …`, `dev tool list`)."

// LeaseLifecycleAllowedCommands are available to a lease holder, independent
// of the task's own allowed_commands.
//
// "To a lease holder" is enforced by where this list is matched, not only by
// this sentence: the rung sits *below* the no-lease refusal in
// evaluateSingleCommand. It used to sit above it, so a session with no task at
// all reached these entries — and the entries include test runners. `pytest -q`
// was allowed with task == nil. That is not an orientation command: running a
// project's tests executes the project's code, with whatever authority this
// process holds, which is the authority a lease exists to allocate.
//
// Entries that genuinely need no lease belong in NoTaskAllowedCommands, where
// the no-lease refusal can honestly point at them.
//
// `dev release`, `dev lease`, `dev scope` and `dev run-cmd` were dropped with
// the Python CLI: leases are released and renewed through the devcouncil_*
// MCP tools, or their `dev tool call` fallback, and none of the old names
// dispatches on the Go host.
var LeaseLifecycleAllowedCommands = []string{
	"dev graph", "dev graph *",
	"dev tool call devcouncil_renew_lease *",
	"dev tool call devcouncil_release_task *",
	"dev tool call devcouncil_verify_task *",
	"python -m pytest *", "uv run python -m pytest *",
	"uv run pytest *", "pytest *",
}

// CommandGate evaluates shell commands against a task's allowlist and against
// the git-safety rules.
type CommandGate struct {
	// GlobalAllowedCommands supplement every task's own allowlist.
	GlobalAllowedCommands []string
	// HardRules mirrors flags.PolicyHardRules.
	HardRules bool
	// Root is the absolute path of the working tree this gate judges for.
	//
	// It exists so that an absolute `…/.venv/bin/dev` can be told apart from
	// the repository's own — see NormalizeAllowlistCommand. Empty is a
	// supported value and it fails closed: with no root to compare against,
	// no absolute path is attributed to this tree, so none is normalised into
	// a bare `dev` and none inherits `dev`'s allowlist entries. A gate that
	// leaves this unset is therefore stricter, never looser.
	Root string
	// Matcher answers the allowlist questions. Nil is GoMatcher. A matcher
	// that fails turns the decision into a denial under
	// RuleCommandEngineUnavailable: an allowlist that cannot be consulted
	// allows nothing.
	Matcher Matcher
}

// maxSubstitutionDepth bounds the recursion into command-substitution
// contents. Each level judges strictly less text than its parent, so the cap
// is unreachable except by adversarial input — and adversarial input is
// exactly what gets refused rather than recursed into forever.
const maxSubstitutionDepth = 8

// EvaluateCommand walks DevCouncil's command ladder.
//
// Git safety runs first and unconditionally. In the Python engine the two
// evaluations are separate entry points — `evaluate_command` for the allowlist
// and `evaluate_hook_command` for git safety — which means a caller that only
// invokes one gets only half the protection. Folding safety into the front of
// the single entry point closes that, and it cannot loosen anything: every
// git-safety outcome is a denial or a warning, never an allow that skips the
// allowlist below.
func (g CommandGate) EvaluateCommand(command string, task *dc.Task) (d Decision) {
	taskID := ""
	if task != nil {
		taskID = task.ID
	}
	defer failClosed(&d, RuleCommandEngineUnavailable, command, taskID, g.HardRules)
	// A refusal for what the gate could not read names the clause it read.
	// When the line names cmd anywhere, it names the whole line instead, so a
	// host attaching DegradedUnreadableOnly (WithUnreadableOnly reads Target)
	// sees the cmd word in another clause; see NamesCmdProgram.
	defer func() {
		if d.Action == Deny && IsUnreadableRule(d.Rule) && !namesCmdProgram(d.Target) && namesCmdProgram(command) {
			d.Target = command
		}
	}()
	// Length is checked once, here, before any rung reads the line. Every rung
	// below is a scan and several recurse, so an unbounded line is an unbounded
	// amount of work handed to the gate by whoever composed the string — and
	// the string is composed by a model. Measured on this machine, a 1.8 MB
	// line of chained substitutions took seven seconds to refuse.
	//
	// It is deliberately not a rung inside the ladder: a rung would be reached
	// per clause, after the splitter had already walked the whole input, which
	// is most of the cost it exists to avoid.
	if len(command) > maxCommandBytes {
		taskID := ""
		if task != nil {
			taskID = task.ID
		}
		return g.noteHardRules(deny(RuleCommandTooLong,
			fmt.Sprintf("Command is %d bytes; the limit is %d. A line this long is not a command "+
				"someone wrote — put the work in a script file and run that.",
				len(command), maxCommandBytes),
			// The line itself is not echoed back into the decision: it is
			// megabytes of model-authored text and Target travels into logs,
			// transcripts and the TUI.
			fmt.Sprintf("<%d-byte command>", len(command)), taskID))
	}
	// Each reading of the line with its variables bound (expandBindings) is
	// judged in full, and the most important refusal among them is the answer,
	// ranked exactly as evaluate ranks clauses.
	readings, truncated := expandBindings(command)
	if truncated {
		// A reading past the caps was never judged, so the line is refused
		// rather than judged on the readings that fit. That refusal is about
		// the gate's reach (an unreadable rule), so it ranks below any hard
		// refusal for what the line does: the line as written and every reading
		// that fit are judged first, and a force push or a credential read among
		// them is reported as itself (see unreadableRules).
		truncation := g.noteHardRules(deny(RuleCommandOperandUnverifiable,
			"A loop or variable in this command takes more values than the gate judges (at most "+
				fmt.Sprint(maxBindingValues)+" values per name and "+fmt.Sprint(maxBindingVariants)+
				" combinations), so some of what it would run was not examined. Split it into smaller loops or name the files.",
			command, taskID))
		decisions := []Decision{truncation}
		for _, reading := range append([]string{command}, readings...) {
			d := g.evaluate(reading, task, 0)
			decisions = append(decisions, d)
			if refusesForWhatItDoes(d) {
				break
			}
		}
		d, _ := mostImportant(decisions)
		return d
	}
	if len(readings) == 1 {
		return g.evaluate(readings[0], task, 0)
	}
	decisions := make([]Decision, 0, len(readings))
	for _, reading := range readings {
		d := g.evaluate(reading, task, 0)
		decisions = append(decisions, d)
		if refusesForWhatItDoes(d) {
			break
		}
	}
	if d, refused := mostImportant(decisions); refused {
		return d
	}
	return decisions[0]
}

// maxCommandBytes bounds the command line the ladder will read.
//
// Generous by two orders of magnitude against anything a person or an agent
// legitimately writes — real command lines are tens of bytes — and small enough
// that the worst measured input costs well under a second to refuse. It is a
// backstop on cost, not a style rule.
const maxCommandBytes = 128 << 10

func (g CommandGate) evaluate(command string, task *dc.Task, depth int) Decision {
	parts := SplitCommandChain(command)
	if len(parts) > 1 {
		// Every clause is judged, and the refusal reported is the most
		// important one, not the first. Returning the first let an earlier
		// clause hide a later one: `date; git push --force` came back as
		// `date`'s soft command.not_allowed, which a posture demotes, so the
		// push ran; `cd src && git push --force` came back as a directory
		// change, which a host may reasonably treat as "not judged" rather
		// than "forbidden". The order is: a hard refusal for what a clause
		// does, then one for what the gate could not read (IsUnreadableRule),
		// then a soft one, then a warning.
		decisions := make([]Decision, 0, len(parts))
		for _, part := range parts {
			d := g.evaluateSingleCommand(part, task, depth)
			decisions = append(decisions, d)
			if refusesForWhatItDoes(d) {
				break
			}
		}
		taskID := ""
		if task != nil {
			taskID = task.ID
		}
		if d, refused := g.wholeLineRefusal(command, taskID); refused {
			decisions = append(decisions, d)
		}
		if d, refused := mostImportant(decisions); refused {
			return d
		}
		return g.noteHardRules(allow("Compound command allowed.", command, taskID))
	}
	return g.evaluateSingleCommand(command, task, depth)
}

func (g CommandGate) evaluateSingleCommand(command string, task *dc.Task, depth int) Decision {
	raw := collapseSpaces(command)
	normalized := NormalizeAllowlistCommandInRoot(command, g.Root)
	taskID := ""
	if task != nil {
		taskID = task.ID
	}

	if normalized == "" {
		return g.noteHardRules(deny(RuleCommandEmpty, "Empty command is not allowed.", command, taskID))
	}

	// Git safety first, ahead of the rungs that refuse what they cannot read.
	// It reads the visible text, which is all it ever reads, and it used to run
	// only after them — so `git push --force origin main <<'EOF'` was refused
	// as a heredoc and the force push was never named. A refusal for what the
	// line does must never be hidden behind one for what the gate could not
	// read (see evaluate).
	var unreadableOperand Decision
	hasUnreadableOperand := false
	var softGitSafety *Decision
	if g.HardRules {
		if d, fired := gitSafety(normalized, taskID); fired && d.Action == Deny {
			if d.Severity == Hard {
				return d
			}
			// Soft git-safety refusals (e.g. command.remote_push) must not hide
			// a hard or unreadable refusal evaluated below (such as
			// `git -C ../sibling push` or `cmd /C '@git push'`), so hold them
			// until after those rungs and return them ahead of the allowlists.
			softCopy := d
			softGitSafety = &softCopy
		}
		// What a read-only command is told to do, which the allowlist entry
		// that admits it never read. Hard and ahead of the allowlists for the
		// same reason git safety is: no lease, grant or posture negotiates it.
		// See RuleCommandGitReadArgument.
		if reason := readOnlyArgumentViolation(command, g.Root); reason != "" {
			return g.noteHardRules(deny(RuleCommandGitReadArgument, reason, normalized, taskID))
		}
		// What any command is told to read: an operand naming a credential
		// file. See RuleCommandSecretRead.
		if reason, unverifiable := secretOperandViolation(command, g.Root); reason != "" {
			if !unverifiable {
				return g.noteHardRules(deny(RuleCommandSecretRead, reason, normalized, taskID))
			}
			// What the gate could not read must not hide a refusal for what
			// the clause does: the harness-only and substitution rungs below
			// still run, and the finding is recorded as unreadable, as the
			// operand rung's is, so a hard refusal elsewhere outranks it.
			unreadableOperand = deny(RuleCommandOperandUnverifiable, reason, normalized, taskID)
			hasUnreadableOperand = true
		}
		// A write of evidence about the agent's own work. See
		// RuleCommandHarnessOnly.
		// It and the remote PR rule below read the same words of the clause,
		// which are split once.
		clause := newClauseSegments(command)
		if reason := harnessOnlyViolationOf(clause); reason != "" {
			return g.noteHardRules(deny(RuleCommandHarnessOnly, reason, normalized, taskID))
		}
		// Remote PR mutations (gh pr merge/close/reopen, mutating gh api PR
		// calls) require a verified single-use signed approval ticket. See
		// RuleCommandRemotePrMutation.
		if reason := remotePrMutationViolation(clause); reason != "" {
			return g.noteHardRules(deny(RuleCommandRemotePrMutation, reason, normalized, taskID))
		}
	}

	var f clauseFindings
	if hasUnreadableOperand {
		f.noteUnreadable(g.noteHardRules(unreadableOperand))
	}
	g.noteOpaqueConstructs(&f, raw, normalized, taskID)
	if d, hard := g.judgeSubstitutions(&f, raw, normalized, task, taskID, depth); hard {
		return d
	}
	g.noteDirectoryChanges(&f, command, normalized, taskID)
	// A command string handed to cmd.exe is judged command by command in place
	// of the operand rung, which would read its /C as a path; see
	// command_cmdexe.go.
	if cs := readCmdString(command); cs.runs {
		return g.judgeCmdString(&f, cs, normalized, task, taskID, depth)
	}
	g.noteUnverifiableOperands(&f, command, normalized, taskID)
	// What the gate could not read outranks the held soft git-safety refusal;
	// that refusal outranks what was noted from inside a substitution. A
	// warning from a span reported first would let this clause's own push
	// run without a grant, since only Deny blocks.
	if f.unreadable != nil {
		return *f.unreadable
	}
	if softGitSafety != nil {
		return *softGitSafety
	}
	if d, found := f.verdict(); found {
		return d
	}

	return g.matchAllowlists(command, raw, normalized, task, taskID)
}

// clauseFindings collects the refusals and warnings one clause's rungs find
// before the allowlists are consulted.
//
// The unreadable rungs (IsUnreadableRule) are collected rather than returned
// on the spot, so a hard refusal found later in the clause — in a
// substitution span, say — still outranks them. The first one found is the
// one reported, in the order evaluateSingleCommand runs the rungs.
type clauseFindings struct {
	unreadable, softInner, warnDecision *Decision
}

func (f *clauseFindings) noteUnreadable(d Decision) {
	if f.unreadable == nil {
		f.unreadable = &d
	}
}

// noteInner records the decision about a command the clause runs inside it —
// a substitution span, a cmd /C string. A hard refusal for what that command
// does is returned with stop=true, to be reported at once; an unreadable or
// soft refusal and a warning are noted for verdict.
func (f *clauseFindings) noteInner(d Decision) (hard Decision, stop bool) {
	switch {
	case d.Action == Deny && IsUnreadableRule(d.Rule):
		f.noteUnreadable(d)
	case d.Action == Deny && d.Severity == Hard:
		return d, true
	case d.Action == Deny:
		if f.softInner == nil {
			f.softInner = &d
		}
	case d.Action == Warn:
		if f.warnDecision == nil {
			f.warnDecision = &d
		}
	}
	return Decision{}, false
}

// verdict reports the most important finding, if there is one: an unreadable
// construct, then a soft refusal from inside a substitution, then a warning.
func (f *clauseFindings) verdict() (Decision, bool) {
	if f.unreadable != nil {
		return *f.unreadable, true
	}
	if f.softInner != nil {
		return *f.softInner, true
	}
	if f.warnDecision != nil {
		return *f.warnDecision, true
	}
	return Decision{}, false
}

// noteOpaqueConstructs notes the constructs whose meaning is not in the text
// being judged: a heredoc and a re-parsing command word.
//
// A live substitution or a heredoc carries code this ladder cannot read:
// an allowlist entry matched against the surrounding line never judged
// what `sh -c` would actually execute inside it. Substitution contents are
// extracted and run through this same gate — so `echo $(date)` is judged
// as both echo and date — and anything the scanner cannot bound is refused
// outright rather than guessed at. A heredoc body is expanded data with no
// reliable static end, so it has no extraction path and is refused. (Its
// lines are still judged: the chain splitter breaks on unquoted newlines,
// so each body line reaches this ladder as a clause of its own.)
func (g CommandGate) noteOpaqueConstructs(f *clauseFindings, raw, normalized, taskID string) {
	if hasHeredoc(raw) {
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandHeredoc,
			"Heredocs carry expanded data with no statically checkable end and are not allowed; "+
				"write the content directly with your file or editing tools instead.", normalized, taskID)))
	}
	// Checked on the raw line, beside the heredoc rung, because it is the same
	// refusal: a construct whose meaning is not in the text being judged. It
	// runs before the substitution rung so that `eval $(...)` is named as the
	// re-parse it is rather than as the substitution it also contains.
	if word, isReparse := reparsingCommandWord(raw); isReparse {
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandReparse,
			"`"+word+"` re-parses its argument as shell code after expansion, so nothing in this "+
				"line — the allowlist match, the git-safety rules, or the redirection targets — "+
				"describes what would actually run; write the commands out directly instead.",
			normalized, taskID)))
	}
}

// judgeSubstitutions runs every live substitution span in raw through this
// same gate, one level deeper. A hard refusal from inside a span is returned
// with hard=true, to be reported at once; everything else is noted in f.
func (g CommandGate) judgeSubstitutions(f *clauseFindings, raw, normalized string, task *dc.Task, taskID string, depth int) (Decision, bool) {
	spans, subErr := liveSubstitutions(raw)
	switch {
	case subErr != nil:
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandSubstitution,
			"Command substitution could not be analysed to its end and is not allowed; "+
				"rewrite without $(), backticks, <() or >().", normalized, taskID)))
	case len(spans) > 0 && depth >= maxSubstitutionDepth:
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandSubstitution,
			"Command substitution nested beyond the analysis limit is not allowed; "+
				"run the inner commands separately.", normalized, taskID)))
	case len(spans) > 0:
		for _, span := range spans {
			d := g.evaluate(span, task, depth+1)
			if d.Action == Deny {
				// The inner refusal is returned under its own rule and
				// severity. It used to be re-issued as a hard
				// command.substitution, which made a refusal negotiable or not
				// according to where the command was written: `date` alone was
				// a soft command.not_allowed a grant or posture could clear,
				// `echo "$(date)"` a hard denial nothing could — though the
				// span was read to its end and nothing about it was opaque.
				// command.substitution stays for what it names: a span the
				// scanner could not bound (the two cases above). A hard inner
				// refusal is still hard, so wrapping `git push --force` in
				// $(…) launders nothing.
				d.Reason = fmt.Sprintf("Substituted command `%s` was denied: %s", clipForReason(span), d.Reason)
				d.Target = normalized
			}
			if hard, stop := f.noteInner(d); stop {
				return hard, true
			}
		}
	}
	return Decision{}, false
}

// noteDirectoryChanges notes a clause that moves where its relative paths
// resolve: a cd/pushd/popd, or git's own directory options.
func (g CommandGate) noteDirectoryChanges(f *clauseFindings, command, normalized, taskID string) {
	// A directory change is refused, not waved through. It used to be allowed
	// on the ground that it "cannot write" — true of the cd itself, and beside
	// the point, because it decides where every relative path *after* it
	// writes. See RuleCommandDirectoryChange.
	if peel := peelCommand(shellWords(command)); cdSegmentRe.MatchString(normalized) || peel.chdir != "" {
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandDirectoryChange,
			"Changing the working directory is not allowed: every relative path in this command "+
				"would then resolve somewhere other than where the gate judged it. Use paths "+
				"relative to the repository root, or run `git -C <registered-worktree>` for "+
				"another worktree of this repository, instead.", normalized, taskID)))
	}

	// git carries its own directory change, and it is the same refusal when it
	// leaves the registered repository family (`--git-dir`, `--work-tree`, or
	// `-C` pointing outside any registered worktree of g.Root).
	if opt, moved := gitDirectoryEscapeInRoot(command, g.Root); moved {
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandDirectoryChange,
			"`git "+opt+"` runs against a working tree other than a registered worktree or the "+
				"working tree this gate judges for, so nothing it does was examined. Run git from "+
				"the repository root or pass `git -C <registered-worktree>` instead.",
			normalized, taskID)))
	}
}

// noteUnverifiableOperands applies the operand rung; see unverifiableOperand.
func (g CommandGate) noteUnverifiableOperands(f *clauseFindings, command, normalized, taskID string) {
	if !g.HardRules {
		return
	}
	if reason := unverifiableOperand(command, g.Root, matcherOf(g.Matcher)); reason != "" {
		f.noteUnreadable(g.noteHardRules(deny(RuleCommandOperandUnverifiable, reason, normalized, taskID)))
	}
}

// matchAllowlists is the last stage of evaluateSingleCommand: the lists a
// clause that nothing above refused is allowed by, in order, and the refusal
// when none admits it.
func (g CommandGate) matchAllowlists(command, raw, normalized string, task *dc.Task, taskID string) Decision {
	m := matcherOf(g.Matcher)
	candidates := allowlistCandidates(command, raw, normalized, g.Root)

	if matchesAnyCandidate(m, NoTaskAllowedCommands, candidates) {
		return g.finish(allow("Bootstrap or read-only command allowed.", normalized, taskID), normalized, taskID)
	}
	if isBoundedShellCompoundFraming(command) {
		return g.finish(allow("Bounded shell compound framing allowed.", normalized, taskID), normalized, taskID)
	}

	// Ordering is the rule, not a detail. Every rung below this point describes
	// what a *lease holder* may do, so the refusal has to come first: with the
	// lifecycle rung above it, a session holding no task reached an allowlist
	// documented as "available to a lease holder" and ran the project's test
	// suite from it. A list that is only lease-gated by its own name is not
	// lease-gated.
	if task == nil {
		return g.noteHardRules(deny(RuleCommandNoLease,
			noLeaseRemedy,
			normalized, ""))
	}

	if matchesAnyCandidate(m, LeaseLifecycleAllowedCommands, candidates) {
		return g.finish(allow("Lease lifecycle or repo maintenance command allowed.", normalized, taskID), normalized, taskID)
	}

	// Allowlist entries are matched against both the raw and normalized forms
	// (plus stripped compound-keyword prefixes and validated `git -C` forms),
	// so a task listing ".venv/bin/dev *" still works while a path-prefixed
	// "dev map" continues to hit the lifecycle patterns after normalization.
	if matchesAnyCandidate(m, task.AllowedCommands, candidates) {
		return g.finish(allow("Command matches task allowed_commands.", normalized, task.ID), normalized, task.ID)
	}
	if matchesAnyCandidate(m, g.GlobalAllowedCommands, candidates) {
		return g.finish(allow("Command matches global allowed commands.", normalized, task.ID), normalized, task.ID)
	}

	return g.noteHardRules(deny(RuleCommandNotAllowed,
		"Command is not in task or global allowlists.", normalized, task.ID))
}

func matchesAnyCandidate(m matching, patterns, candidates []string) bool {
	for _, c := range candidates {
		if m.any(patterns, c) {
			return true
		}
	}
	return false
}

// allowlistCandidates lists the spellings of a clause an allowlist pattern is
// tried against.
//
// Security impact (ft-cb00d69d). The leading do/then/else/{/! words and a
// validated `git -C <registered worktree>` option are stripped only to add a
// candidate, never to replace the clause: the stripped text is what the shell
// runs after the keyword, so a pattern for `git push *` admits `then git push`
// exactly as it admits `git push`. Every earlier rung has already judged the
// unstripped clause, and a -C that leaves the registered worktrees is refused
// before this point (RuleCommandDirectoryChange), so stripping widens no
// pattern beyond the command it names. Pinned by TestCompoundFramingAttackRound.
func allowlistCandidates(command, raw, normalized, root string) []string {
	var out []string
	add := func(s string) {
		if s == "" {
			return
		}
		for _, have := range out {
			if have == s {
				return
			}
		}
		out = append(out, s)
	}
	add(normalized)
	add(raw)
	addWithGitStripped := func(src string) {
		add(NormalizeAllowlistCommandInRoot(src, root))
		add(collapseSpaces(src))
		if stripped := stripValidatedGitDirectoryOptions(src, root); stripped != "" && stripped != src {
			add(NormalizeAllowlistCommandInRoot(stripped, root))
			add(collapseSpaces(stripped))
		}
	}
	addWithGitStripped(command)
	spans := scanShellWords(command)
	k := 0
	for k < len(spans) && !spans[k].anyQuoted && (spans[k].text == "do" || spans[k].text == "then" || spans[k].text == "else" || spans[k].text == "{" || spans[k].text == "!") {
		k++
	}
	if k > 0 && k < len(spans) {
		parts := make([]string, 0, len(spans)-k)
		for _, sp := range spans[k:] {
			parts = append(parts, sp.raw)
		}
		addWithGitStripped(strings.Join(parts, " "))
	}
	return out
}

var boundedCompoundKeywords = map[string]bool{
	"done": true, "fi": true, "esac": true, "}": true,
	"do": true, "then": true, "else": true,
}

// isBoundedShellCompoundFraming reports whether clause is purely bounded
// literal shell compound framing — either a single unquoted compound
// delimiter/closer (`done`, `fi`, `esac`, `}`, `do`, `then`, `else`) or a
// `for <var> in <literal...>` header with at most maxBindingValues literal
// items (maxBindingValues, the same cap lineBindings binds under).
//
// Security impact (ft-cb00d69d). What it admits: a clause with no executable
// word at all — a lone delimiter, or a for-header whose items are literals —
// and nothing else; any other word, quoted keyword, expansion, glob, operator
// or redirection makes it false. Why it may be consulted before the no-lease
// refusal in matchAllowlists: the clause runs nothing and its items are only
// bound as words, never read, so there is nothing a lease would gate; the
// commands in the loop body are separate clauses and each meets every rung
// (secret operands via expandBindings — which binds exactly the items this
// function admits, through the shared forHeader parser, and refuses a line it
// would have to truncate — redirects, the lease refusal) itself.
// Refusing framing without a task would instead break every no-task loop whose
// body is a bootstrap command. Pinned by TestCompoundFramingAttackRound.
func isBoundedShellCompoundFraming(clause string) bool {
	words := shellWords(clause)
	if len(words) == 0 {
		return false
	}
	if len(words) == 1 && !words[0].anyQuoted && boundedCompoundKeywords[words[0].text] {
		return true
	}
	for len(words) > 0 && !words[0].anyQuoted && (words[0].text == "do" || words[0].text == "then" || words[0].text == "else" || words[0].text == "{") {
		words = words[1:]
	}
	_, items, ok := forHeader(words)
	if !ok || len(items) > maxBindingValues {
		return false
	}
	for _, item := range items {
		if item.expands || !literalBindingValue(item.text) {
			return false
		}
	}
	return true
}

func stripValidatedGitDirectoryOptions(clause, root string) string {
	spans := scanShellWords(clause)
	if len(spans) == 0 {
		return ""
	}
	words := make([]shellWord, len(spans))
	for i, sp := range spans {
		words[i] = sp.shellWord
	}
	out := make([]string, 0, len(spans))
	for i := 0; i < len(spans); {
		out = append(out, spans[i].raw)
		if !isGitWord(spans[i].text) {
			i++
			continue
		}
		if _, _, escaped := resolveGitClauseWorktree(words, i, root); escaped {
			i++
			continue
		}
		j := i + 1
		for j < len(spans) {
			w := words[j]
			if !w.quotedHead {
				if targetNext, isRedir := redirectionPrefix(w.text); isRedir {
					out = append(out, spans[j].raw)
					j++
					if targetNext && j < len(spans) {
						out = append(out, spans[j].raw)
						j++
					}
					continue
				}
			}
			if w.text == "--" || w.text == "-" || !strings.HasPrefix(w.text, "-") {
				break
			}
			name, _, _, next := stepGitGlobalOption(words, j)
			if name == "-C" {
				j = next
				continue
			}
			for k := j; k < next && k < len(spans); k++ {
				out = append(out, spans[k].raw)
			}
			j = next
		}
		i = j
	}
	return strings.Join(out, " ")
}

// ansiCQuote is the scanner state inside a $'…' span.
//
// sh's ANSI-C quoting is not an ordinary single quote: a backslash escapes
// inside it, so a dollar-quote span holding a backslash-escaped quote is one
// word containing a quote character, and everything after that span is
// UNQUOTED. Reading it as a plain '…' swallows the rest of the line — which is
// how `echo $[backslash-quote span] ; mkdir OWNED` reached the gate as a
// single command. It is therefore its own state, not a flag on the
// single-quote one.
const ansiCQuote = rune(-1)

// shellQuoteStep advances past exactly one quoting construct at runes[i],
// given the quote state on entry. It returns the index one past what it
// consumed, the resulting state, and whether it consumed anything at all.
//
// Every scanner in this file routes its quote handling through here. They each
// used to carry their own copy of the rules and had drifted: the chain splitter
// alone had no unquoted-backslash case, so `echo \'` flipped it INTO a quoted
// span while sh — which reads \' as a literal quote character and stays
// unquoted — went on to run whatever followed the next `;`. One owner for the
// rules is what makes that drift impossible rather than merely fixed once.
//
// handled=false means the rune is not part of the quoting grammar and the
// caller must decide what it is. That happens in the unquoted state, and in the
// "…" state, where command substitutions still execute.
func shellQuoteStep(runes []rune, i int, quote rune) (next int, newQuote rune, handled bool) {
	n := len(runes)
	r := runes[i]
	switch quote {
	case ansiCQuote:
		if r == '\\' && i+1 < n {
			return i + 2, quote, true
		}
		if r == '\'' {
			return i + 1, 0, true
		}
		return i + 1, quote, true
	case '\'':
		// Inside '…' nothing is special but the closing quote — a backslash
		// there is an ordinary character.
		if r == '\'' {
			return i + 1, 0, true
		}
		return i + 1, quote, true
	case '"':
		if r == '\\' && i+1 < n {
			return i + 2, quote, true
		}
		if r == '"' {
			return i + 1, 0, true
		}
		return i, quote, false
	default: // unquoted
		switch {
		case r == '\\':
			// A backslash quotes the single next character, whatever it is —
			// a quote, an operator, or a newline. A trailing one quotes
			// nothing and is consumed on its own.
			if i+1 < n {
				return i + 2, 0, true
			}
			return i + 1, 0, true
		case r == '$' && i+1 < n && runes[i+1] == '\'':
			return i + 2, ansiCQuote, true
		case r == '\'':
			return i + 1, '\'', true
		case r == '"':
			return i + 1, '"', true
		}
		return i, 0, false
	}
}

// SplitCommandChain splits a shell command line on &&, ||, ;, |, a lone &,
// and unquoted newlines — every operator sh treats as a command boundary.
// Quoting is read through shellQuoteStep, so single quotes, double quotes,
// $'…' spans and backslash escapes are honoured exactly as sh honours them. A
// boundary the splitter misses is a second command hidden inside one string
// the gate judges once, so anything the shell could read as "start another
// command" splits here; splitting too much costs nothing, because each part is
// judged on its own merits anyway.
func SplitCommandChain(command string) []string {
	var parts []string
	var cur strings.Builder
	quote := rune(0)
	runes := []rune(command)
	n := len(runes)
	flush := func() {
		if s := strings.TrimSpace(cur.String()); s != "" {
			parts = append(parts, s)
		}
		cur.Reset()
	}
	for i := 0; i < n; {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			cur.WriteString(string(runes[i:next]))
			quote = nq
			i = next
			continue
		}
		r := runes[i]
		if quote != 0 {
			// Only the "…" state reaches here. Its contents are one word as
			// far as command boundaries go; the substitution rung judges the
			// code that still executes inside it. Step over nested $(…),
			// $((…)) and `…` spans so quotes inside them cannot toggle the
			// outer double-quote state and swallow trailing commands.
			if r == '$' && i+2 < n && runes[i+1] == '(' && runes[i+2] == '(' {
				if _, next, ok := scanArithmetic(runes, i); ok {
					cur.WriteString(string(runes[i:next]))
					i = next
					continue
				}
			} else if r == '$' && i+1 < n && runes[i+1] == '(' {
				if _, next, err := scanParenSpan(runes, i+1); err == nil {
					cur.WriteString(string(runes[i:next]))
					i = next
					continue
				}
			} else if r == '`' {
				if _, next, err := scanBacktickSpan(runes, i); err == nil {
					cur.WriteString(string(runes[i:next]))
					i = next
					continue
				}
			}
			cur.WriteRune(r)
			i++
			continue
		}
		switch {
		case r == ';' || r == '|':
			if r == '|' && i+1 < n && runes[i+1] == '|' {
				i++
			}
			flush()
			i++
		case r == '&' && i+1 < n && runes[i+1] == '&':
			i += 2
			flush()
		case r == '&':
			// sh reads '&' as a control operator except where it completes a
			// redirection: `2>&1` and `>&2` duplicate descriptors, and `&>` /
			// `&>>` are themselves redirections. Those stay text. Anything
			// else — backgrounding, with or without a trailing space — is a
			// command boundary, because the backgrounded job runs just the
			// same.
			if i > 0 && runes[i-1] == '>' {
				cur.WriteRune(r)
				i++
				break
			}
			if i+1 < n && runes[i+1] == '>' {
				cur.WriteRune('&')
				cur.WriteRune('>')
				i += 2
				if i < n && runes[i] == '>' {
					cur.WriteRune('>')
					i++
				}
				break
			}
			flush()
			i++
		case r == '\n' || r == '\r':
			// An unquoted newline is sh's statement separator.
			flush()
			i++
		default:
			cur.WriteRune(r)
			i++
		}
	}
	flush()
	return parts
}

// finish applies the git-safety warnings to a command the allowlist accepted,
// so a protected-branch push is still flagged even when a task allows "git *".
func (g CommandGate) finish(d Decision, normalized, taskID string) Decision {
	if g.HardRules {
		if safety, fired := gitSafety(normalized, taskID); fired {
			return g.noteHardRules(safety)
		}
	}
	return g.noteHardRules(d)
}

// GitSafety evaluates only the git-safety rules, mirroring DevCouncil's
// `evaluate_hook_command` exactly so the two can be compared command for
// command. Returns an allow when no rule fires.
//
// EvaluateCommand calls the same rules; this entry point exists because the
// incumbent exposes them separately and parity has to be provable at that
// granularity.
func GitSafety(command string) Decision {
	normalized := collapseSpaces(command)
	if normalized == "" {
		return allow("No command detected.", normalized, "")
	}
	if d, fired := gitSafety(normalized, ""); fired {
		return d
	}
	return allow("Command is allowed.", normalized, "")
}

// gitSafety returns the git-safety verdict and whether any rule fired.
//
// The rules are matched against the line as normalised *and* against a
// dequoted reading of it. Quoting is how sh hides characters from word
// splitting while still concatenating them into one argument, so
// `--no-'v'erify` reaches git as `--no-verify` and `git "reset" --hard` as an
// ordinary reset — a check that only reads the raw text is bypassed by
// exactly the commands worth catching. Checking both readings costs at most a
// false positive on a command that merely prints forbidden text, which is the
// safe direction for this rung.
func gitSafety(normalized, taskID string) (Decision, bool) {
	return gitSafetyAt(normalized, taskID, 0, nil)
}

// gitSafetyAt is gitSafety for a line nested depth command strings deep. A
// line handed to a shell as a command string (`sh -c '…'`, `bash -lc "…"`) is
// also judged on its own, as that shell reads it (shellCommandStrings): the
// redirection and computed-subcommand readings below find `git` by its
// position in a command, and inside the quotes of the outer line it is not in
// one, so `sh -c 'git 2>&1 push'` and `sh -c 'git $(echo push)'` were read as
// an `sh` command with one quoted argument.
//
// clause, when it is not nil and holds exactly this line, supplies the line's
// segment words already split for the harness-only and remote pull-request
// rules, which are the words shellCommandStrings reads.
func gitSafetyAt(normalized, taskID string, depth int, clause *clauseSegments) (Decision, bool) {
	// A soft refusal or a warning for the line must not hide a hard refusal
	// for a command string it runs, so only a hard one ends the search; the
	// first of the others, the one reported before, is reported at the end.
	var held firstGitSafety
	if d, ok := gitSafetyLine(normalized, taskID); ok {
		if refusesForWhatItDoes(d) {
			return d, true
		}
		held.note(d)
	}
	var bodies []string
	if clause != nil && clause.clause == normalized {
		bodies = shellCommandStringsIn(clause.words())
	} else {
		bodies = shellCommandStrings(normalized)
	}
	for _, body := range bodies {
		if depth >= maxHarnessDepth {
			if strings.Contains(strings.ToLower(body), "git") {
				held.note(deny(RuleCommandRemotePush,
					"A git command nested more than four command strings deep cannot be read to the end, so the gate "+
						"cannot tell it is not a push; remote git pushes require explicit authorization.", normalized, taskID))
				break
			}
			continue
		}
		if d, ok := gitSafetyAt(collapseSpaces(body), taskID, depth+1, nil); ok {
			if refusesForWhatItDoes(d) {
				return d, true
			}
			held.note(d)
		}
	}
	return held.d, held.ok
}

// firstGitSafety holds the first git-safety verdict that did not end the
// search (a soft refusal or a warning). It is reported only when no reading
// finds a hard refusal; which of the others is reported is unchanged.
type firstGitSafety struct {
	d  Decision
	ok bool
}

func (f *firstGitSafety) note(d Decision) {
	if !f.ok {
		f.d, f.ok = d, true
	}
}

// shellCommandStrings returns the arguments of a line that a program in it
// hands to a shell as a command line, as the shell receives them (quotes
// removed): the same arguments the harness-only and remote pull-request rules
// recurse into — a word with whitespace or an operator after a command runner
// (`sh`, `bash`, `sudo`, `env`, …), after a code flag (`-c`, `-lc`, `-xc`), or
// after an expanded command word.
func shellCommandStrings(text string) []string {
	return shellCommandStringsIn(commandSegmentWords(text))
}

// shellCommandStringsIn is shellCommandStrings over the words of a line's
// segment readings (commandSegmentWords).
func shellCommandStringsIn(segments [][]shellWord) []string {
	var out []string
	seen := map[string]bool{}
	for _, words := range segments {
		runner := false
		for i, word := range words {
			if i > 0 && (words[0].expands || codeFlag(words[i-1].text)) {
				runner = true
			}
			if runner && strings.ContainsAny(word.text, " \t\n;&|") {
				line := word.text
				if strings.HasPrefix(line, "-") {
					if _, value, ok := strings.Cut(line, "="); ok {
						line = value
					}
				}
				if !seen[line] {
					seen[line] = true
					out = append(out, line)
				}
			}
			base := strings.ToLower(path.Base(strings.ReplaceAll(strings.TrimLeft(word.text, "({"), `\`, "/")))
			if commandRunners[strings.TrimSuffix(base, ".exe")] {
				runner = true
			}
		}
	}
	return out
}

func gitSafetyLine(normalized, taskID string) (Decision, bool) {
	variants := []string{normalized}
	add := func(v string) {
		for _, have := range variants {
			if have == v {
				return
			}
		}
		variants = append(variants, v)
	}
	if dq := shellDequote(normalized); dq != normalized {
		add(dq)
	}
	// The line is also read without its redirections, as sh and as bash
	// split it, and with its substitutions cut out (redirectionReadings). A
	// redirection may stand between `git` and its subcommand, and a
	// substitution may be the value of a global option, and neither is a word
	// git is handed: `git 2>&1 push`, `git -c x=$(echo y) push`. Each of those
	// readings is dequoted after its redirections are removed, so a quoted
	// binary word (`'git' 2>&1 push`, `g''it >/dev/null push`) is read as git;
	// the line is never dequoted before they are removed, because a quoted
	// `'>'` is a literal argument, not an operator to remove.
	readings := redirectionReadings(normalized)
	for _, v := range readings[1:] {
		add(v)
		add(shellDequote(v))
	}
	// Each variant is also read with git's global options removed. The rules
	// below are written against `git <subcommand> …` and matched by adjacency,
	// so anything git accepts between the two hides the subcommand from them:
	// `git -C . push --force`, `git -c core.pager=cat push --force` and
	// `git --no-pager push --force` all force-push and none of them matched.
	// Added as extra readings rather than as a replacement, because every
	// outcome this rung produces is a denial or a warning — one more reading
	// can only catch more, never excuse something the plain text already
	// convicted.
	for _, v := range append([]string(nil), variants...) {
		if stripped := stripGitGlobalOptions(v); stripped != v {
			add(stripped)
		}
	}
	// Only a hard refusal ends the search: a soft refusal or a warning from
	// one reading (a push that another reading would call a dry run) must not
	// hide a hard refusal from a later reading or from the hook-bypass rules
	// below (`env -i git push … -n 3>&-…` both pushes and clears the managed
	// hooks). The first of the others is reported at the end.
	var held firstGitSafety
	for _, variant := range variants {
		if d, ok := gitSafetyVariant(strings.ToLower(variant), taskID); ok {
			if refusesForWhatItDoes(d) {
				return d, true
			}
			held.note(d)
		}
	}
	// The hook-bypass readings below find `git` by its position in a command,
	// so they are asked of the line read without its redirections too
	// (redirectionReadings), not only the raw line: a redirection between
	// `git` and its subcommand (`git 2>&1 commit -n`) hides the subcommand
	// from the raw line. They read each word through shellWords, which already
	// removes its quotes, so they are not asked of the dequoted readings: those
	// split a quoted message (`git commit -m 'fix -n'`) into words git never
	// sees. Each reading can only add a refusal. A reading is split into
	// words once and the four readings below share them.
	for _, variant := range readings {
		words := shellWords(variant)
		if gitCommitShortNoVerify(words) {
			return deny(RuleCommandBypassFlag, "Skipping verification hooks (`git commit -n`) is not allowed.", normalized, taskID), true
		}
		if gitConfigWrite(words) {
			return deny(RuleCommandBypassFlag, "Modifying git configuration (`git config`) is not allowed.", normalized, taskID), true
		}
		if envClearsGitHooks(words) {
			return deny(RuleCommandBypassFlag, "Clearing the environment before running git (`env -i`) bypasses managed hooks and is not allowed.", normalized, taskID), true
		}
		if sub, blocked := gitPlumbingBypass(words); blocked {
			return deny(RuleCommandBypassFlag, fmt.Sprintf("Raw git plumbing (`git %s`) bypasses verification hooks and is not allowed.", sub), normalized, taskID), true
		}
	}
	return held.d, held.ok
}

// gitDirectoryEscape reports whether a git invocation redirects itself at a
// working tree other than the one the gate judges for, and names the option.
//
// These are exactly the global options stripGitGlobalOptions already knows how
// to skip past; this rung is what keeps skipping them from being the same as
// ignoring them.
func gitDirectoryEscape(command string) (string, bool) {
	return gitDirectoryEscapeInRoot(command, "")
}

func gitDirectoryEscapeInRoot(command, root string) (string, bool) {
	words := shellWords(command)
	for i, w := range words {
		if !isGitWord(w.text) {
			continue
		}
		if _, opt, escaped := resolveGitClauseWorktree(words, i, root); escaped {
			return opt, true
		}
	}
	return "", false
}

// gitGlobalOptionsWithValue are git's global options that consume the word
// after them when they are written without `=`. `git -C ../elsewhere push` is
// three words before the subcommand, not one.
var gitGlobalOptionsWithValue = map[string]bool{
	"-C": true, "-c": true,
	"--exec-path": true, "--git-dir": true, "--work-tree": true,
	"--namespace": true, "--super-prefix": true, "--config-env": true,
	"--attr-source": true,
}

// isGitWord reports whether a word invokes git, by the name or by a path
// ending in it.
func isGitWord(word string) bool {
	if word == "git" || word == "git.exe" {
		return true
	}
	i := strings.LastIndexAny(word, `/\`)
	if i < 0 {
		return false
	}
	base := word[i+1:]
	return base == "git" || base == "git.exe"
}

// stripGitGlobalOptions rewrites every git invocation in the line so that the
// word after `git` is its subcommand.
//
// It is deliberately textual and deliberately greedy: it drops any option-like
// word between `git` and the first word that is not one, plus the value of the
// options that take a separate one. Over-stripping costs a false positive on a
// line that merely mentions git — the same trade the dequoted reading already
// makes, and the same safe direction — while under-stripping costs a force
// push that no rule saw.
func stripGitGlobalOptions(command string) string {
	spans := scanShellWords(command)
	words := make([]shellWord, len(spans))
	for i, sp := range spans {
		words[i] = sp.shellWord
	}
	out := make([]string, 0, len(spans))
	for i := 0; i < len(spans); {
		out = append(out, spans[i].raw)
		if !isGitWord(spans[i].text) {
			i++
			continue
		}
		j := i + 1
		for j < len(spans) && strings.HasPrefix(spans[j].text, "-") {
			_, _, _, next := stepGitGlobalOption(words, j)
			j = next
		}
		i = j
	}
	return strings.Join(out, " ")
}

func gitSafetyVariant(lowered, taskID string) (Decision, bool) {
	if strings.Contains(lowered, "--no-gpg-sign") {
		return deny(RuleCommandBypassFlag, "Skipping commit signing (--no-gpg-sign) is not allowed.", lowered, taskID), true
	}
	if strings.Contains(lowered, "--no-verify") {
		return deny(RuleCommandBypassFlag, "Skipping verification hooks (--no-verify) is not allowed.", lowered, taskID), true
	}
	if strings.Contains(lowered, "core.hookspath") {
		return deny(RuleCommandBypassFlag, "Overriding core.hooksPath is not allowed.", lowered, taskID), true
	}
	if strings.Contains(lowered, "git_config_parameters") ||
		strings.Contains(lowered, "git_config_count") ||
		strings.Contains(lowered, "git_config_key_") {
		return deny(RuleCommandBypassFlag, "Modifying or unsetting git config environment overrides (GIT_CONFIG_PARAMETERS) is not allowed.", lowered, taskID), true
	}
	// Each git-safety pattern starts with the literal `git`, so on a line
	// without it none of them can match and none is run.
	namesGit := strings.Contains(lowered, "git")
	if namesGit && hardResetProtectedRe.MatchString(lowered) {
		return deny(RuleCommandProtectedReset, "Protected branch hard resets are not allowed.", lowered, taskID), true
	}
	// The refspec form (`git push origin +HEAD:master`) forces a
	// non-fast-forward update without carrying --force.
	if namesGit && (forcePushFlagRe.MatchString(lowered) || forcePushPlusRefspecRe.MatchString(lowered)) {
		return deny(RuleCommandForcePush, "Force pushes are not allowed.", lowered, taskID), true
	}
	// Non-dry-run remote pushes are soft-denied so autonomous agents cannot
	// push without an explicit human grant.
	if namesGit && remotePushRe.MatchString(lowered) && !everyGitPushIsDryRun(lowered) {
		return deny(RuleCommandRemotePush, "Remote git pushes require explicit authorization.", lowered, taskID), true
	}
	// A git subcommand the shell computes (`git $(echo push)`, `git ${x:-push}`)
	// is not in the line, so it may be a push: it needs the same grant.
	if computedGitSubcommand(lowered) {
		return deny(RuleCommandRemotePush,
			"The git subcommand is computed by the shell, so the gate cannot tell it is not a push; "+
				"remote git pushes require explicit authorization. Spell the subcommand out.", lowered, taskID), true
	}
	if namesGit && protectedBranchPushRe.MatchString(lowered) {
		return warn(RuleCommandProtectedPush,
			"Direct pushes to protected branches should go through verification gates.", lowered, taskID), true
	}
	return Decision{}, false
}

// gitPushValuedOptions are the git push long options that take their value
// as the next word when written without '='.
var gitPushValuedOptions = []string{"--repo", "--receive-pack", "--exec", "--push-option"}

// everyGitPushIsDryRun reports whether the line holds at least one git push
// invocation and every one of them is a dry run, read from the words git
// itself parses: a `#` comment, the value of -o/--push-option/--repo/
// --receive-pack/--exec, and anything after `--` do not count, and the last
// of --dry-run/-n and --no-dry-run wins.
//
// The exemption is read only from a push whose every word is literal: a
// word the shell can change — a substitution, a parameter or arithmetic
// expansion, $'…' or $"…", a brace or glob pattern, a leading `~` — makes
// that push not a dry run, because the text git is handed is not in the
// line (`$(echo --no-dry-run)`, `-$(echo o)n`, `~-` with OLDPWD set). A
// command substitution is cut out of the line first, so its own words are
// never read as the push's: that span is judged by its own gate call
// (judgeSubstitutions). A line whose substitutions cannot be bounded is not
// a dry run.
func everyGitPushIsDryRun(text string) bool {
	text, ok := withoutSubstitutions(text)
	if !ok {
		return false
	}
	// sh and bash split `cmd &>f arg` differently, so the line is a dry run
	// only when it is one as either shell reads it. It must also be one when
	// the line is cut at every `&` and `|`, the reading this scan used before
	// it knew redirections: a -n after `2>&1` is not credited, so no line this
	// scan refused before is excused now.
	return everyGitPushInSegmentsIsDryRun(commandSegments(text)) &&
		everyGitPushInSegmentsIsDryRun(bashCommandSegments(text)) &&
		everyGitPushInSegmentsIsDryRun(operatorSegments(text))
}

func everyGitPushInSegmentsIsDryRun(segments []string) bool {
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
			if !isGitWord(strings.TrimLeft(words[i].text, "({")) {
				continue
			}
			j := i + 1
			for j < len(words) && strings.HasPrefix(words[j].text, "-") {
				_, _, _, j = stepGitGlobalOption(words, j)
			}
			if j >= len(words) || words[j].text != "push" {
				continue
			}
			found = true
			for _, w := range words[j+1:] {
				if !literalShellWord(w) {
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

// literalShellWord reports whether sh hands the command this word exactly as
// shellWords reads it: no expansion character where sh expands it (which
// includes the `$_` withoutSubstitutions leaves for a cut span, $'…' and
// $"…", brace and glob characters) and no unquoted leading `~`, which sh
// replaces with a home directory, $PWD or $OLDPWD.
func literalShellWord(w shellWord) bool {
	if w.expands || w.ansiC {
		return false
	}
	return w.quotedHead || !strings.HasPrefix(w.text, "~")
}

// pushArgsWithoutRedirects returns the words of a git push that git itself
// is handed: a redirection operator and its target are the shell's, not
// git's, so `git push origin feat <> -n` opens a file named -n and pushes for
// real. Only an unquoted word that is wholly a redirection (`<>`, `2<>x`,
// `<`, `2>&1`) is stepped over, with the next word when the target is not in
// the operator's own word. Any other word holding `<` or `>` — an operator
// glued to an argument (`-v< -n`), a quoted or escaped one, `{fd}<>` — is one
// this scan cannot bound, and it reports false so the line is not read as a
// dry run.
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
		if strings.HasPrefix(w.text, "&>") {
			// bash's `&>f` / `&>>f`; sh never hands this word to the push,
			// it splits the line at the `&`.
			target := strings.TrimPrefix(strings.TrimPrefix(w.text, "&>"), ">")
			if strings.ContainsAny(target, "<>&|") {
				return nil, false
			}
			if target == "" {
				i++
			}
			continue
		}
		targetIsNextWord, isRedirect := redirectionPrefix(w.text)
		if !isRedirect {
			return nil, false
		}
		if targetIsNextWord {
			i++
		}
	}
	return args, true
}

// gitPushArgsDryRun reports whether git push, given these arguments, runs as
// a dry run. Only a plain literal word sets the dry run: a word sh expands
// (`-n$x`, `-[n]`) is not the text git is handed. everyGitPushIsDryRun
// refuses such a push before it gets here; the check is kept so this
// function stays sound on its own.
func gitPushArgsDryRun(args []shellWord) bool {
	dryRun := false
	for i := 0; i < len(args); i++ {
		tok := args[i].text
		literal := !args[i].expands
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
				if tok[k] == 'n' && literal {
					dryRun = true
				}
			}
		}
	}
	return dryRun
}

// withoutSubstitutions returns text with every live substitution span that
// liveSubstitutions reports — $( … ), $(( … )), a backtick span, <( … ) and
// >( … ) — and every ${ … } parameter expansion and legacy $[ … ] arithmetic
// expansion replaced by `$_`, delimiters included. The words inside
// `${x:+ -n}` or `$[ -n ]` are not arguments of the command around them, and
// the `$` keeps the word marked as expanding: what the span produces is not
// in the line. It reports false when a span cannot be bounded.
func withoutSubstitutions(text string) (string, bool) {
	if _, err := liveSubstitutions(text); err != nil {
		return "", false
	}
	runes := []rune(text)
	n := len(runes)
	var out strings.Builder
	quote := rune(0)
	i := 0
	for i < n {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			out.WriteString(string(runes[i:next]))
			quote = nq
			i = next
			continue
		}
		r := runes[i]
		next := -1
		switch {
		case r == '`':
			_, end, err := scanBacktickSpan(runes, i)
			if err != nil {
				return "", false
			}
			next = end
		case r == '$' && i+2 < n && runes[i+1] == '(' && runes[i+2] == '(':
			_, end, ok := scanArithmetic(runes, i)
			if !ok {
				return "", false
			}
			next = end
		case r == '$' && i+1 < n && runes[i+1] == '(':
			_, end, err := scanParenSpan(runes, i+1)
			if err != nil {
				return "", false
			}
			next = end
		case quote == 0 && (r == '<' || r == '>') && i+1 < n && runes[i+1] == '(':
			_, end, err := scanParenSpan(runes, i+1)
			if err != nil {
				return "", false
			}
			next = end
		case r == '$' && i+1 < n && (runes[i+1] == '{' || runes[i+1] == '['):
			end, ok := scanExpansionSpan(runes, i, 0)
			if !ok {
				return "", false
			}
			next = end
		}
		if next < 0 {
			out.WriteRune(r)
			i++
			continue
		}
		out.WriteString("$_")
		i = next
	}
	return out.String(), true
}

// scanExpansionSpan consumes a ${ … } or $[ … ] span starting at the `$` and
// returns the index one past its close, or false when it does not close or
// nests past maxSubstitutionDepth. Inside the span quotes are honoured, and
// nested $( … ), $(( … )), backtick, ${ … } and $[ … ] spans are consumed
// whole. A bare `{` does not nest in ${ … } — bash closes `${x:-{}` at the
// first `}` — while `[` does nest in $[ … ], as in `$[ a[0] ]`.
func scanExpansionSpan(runes []rune, start, depth int) (int, bool) {
	n := len(runes)
	if depth > maxSubstitutionDepth || start+1 >= n || runes[start] != '$' {
		return 0, false
	}
	open := runes[start+1]
	closer := '}'
	if open == '[' {
		closer = ']'
	} else if open != '{' {
		return 0, false
	}
	level := 1
	quote := rune(0)
	for j := start + 2; j < n; {
		if next, nq, handled := shellQuoteStep(runes, j, quote); handled {
			quote = nq
			j = next
			continue
		}
		r := runes[j]
		switch {
		case r == '$' && j+2 < n && runes[j+1] == '(' && runes[j+2] == '(':
			_, next, ok := scanArithmetic(runes, j)
			if !ok {
				return 0, false
			}
			j = next
		case r == '$' && j+1 < n && runes[j+1] == '(':
			_, next, err := scanParenSpan(runes, j+1)
			if err != nil {
				return 0, false
			}
			j = next
		case r == '`':
			_, next, err := scanBacktickSpan(runes, j)
			if err != nil {
				return 0, false
			}
			j = next
		case r == '$' && j+1 < n && (runes[j+1] == '{' || runes[j+1] == '['):
			next, ok := scanExpansionSpan(runes, j, depth+1)
			if !ok {
				return 0, false
			}
			j = next
		case quote == 0 && open == '[' && r == '[':
			level++
			j++
		case quote == 0 && r == closer:
			level--
			if level == 0 {
				return j + 1, true
			}
			j++
		default:
			j++
		}
	}
	return 0, false
}

// eachGitInvocation finds each git invocation in a command's words
// (shellWords) and calls fn with the lowercased subcommand name and the
// arguments following it.
func eachGitInvocation(words []shellWord, fn func(sub string, args []shellWord) bool) bool {
	for i := 0; i < len(words); i++ {
		if !isGitWord(words[i].text) {
			continue
		}
		j := i + 1
		for j < len(words) && strings.HasPrefix(words[j].text, "-") {
			_, _, _, next := stepGitGlobalOption(words, j)
			j = next
		}
		if j < len(words) {
			if fn(strings.ToLower(words[j].text), words[j+1:]) {
				return true
			}
		}
	}
	return false
}

// gitCommitOptionsWithValue are the git commit long options that take their
// value as the next word.
var gitCommitOptionsWithValue = map[string]bool{
	"--message": true, "--file": true, "--reuse-message": true, "--reedit-message": true,
	"--author": true, "--date": true, "--cleanup": true, "--fixup": true, "--squash": true,
	"--untracked-files": true, "--pathspec-from-file": true, "--trailer": true,
	"--template": true, "--gpg-sign": true,
}

// gitCommitShortNoVerify reports whether a `git commit` invocation carries `-n`
// (short form of `--no-verify`), standalone or clustered with other short flags
// (e.g. `-anm`), without false-positiving on `-m` message text or non-commit
// subcommands like `git log -n 5`.
func gitCommitShortNoVerify(words []shellWord) bool {
	return eachGitInvocation(words, func(sub string, args []shellWord) bool {
		if sub != "commit" {
			return false
		}
		skipNext := false
		for _, w := range args {
			arg := w.text
			if skipNext {
				skipNext = false
				continue
			}
			if arg == "--" {
				break
			}
			if strings.HasPrefix(arg, "--") {
				if gitCommitOptionsWithValue[arg] {
					skipNext = true
				}
				continue
			}
			if strings.HasPrefix(arg, "-") && len(arg) > 1 {
				for k := 1; k < len(arg); k++ {
					switch arg[k] {
					case 'n':
						return true
					case 'm', 'F', 'C', 'c', 't', 'u', 'S':
						if k == len(arg)-1 {
							skipNext = true
						}
						k = len(arg) // rest of cluster is the option's value
					}
				}
			}
		}
		return false
	})
}

// The words gitConfigWrite reads a `git config` invocation by.
var (
	gitConfigWriteFlags = map[string]bool{
		"-e": true, "--edit": true, "--unset": true, "--unset-all": true,
		"--add": true, "--replace-all": true, "--remove-section": true, "--rename-section": true,
	}
	gitConfigWriteSubcommands = map[string]bool{
		"set": true, "unset": true, "edit": true, "remove-section": true, "rename-section": true,
	}
	gitConfigReadFlags = map[string]bool{
		"-l": true, "--list": true, "--get": true, "--get-all": true,
		"--get-regexp": true, "--get-urlmatch": true, "--get-color": true, "--get-colorbool": true,
	}
	gitConfigReadSubcommands = map[string]bool{
		"list": true, "get": true,
	}
	gitConfigOptionsWithValue = map[string]bool{
		"-f": true, "--file": true, "--blob": true, "--type": true,
		"--default": true, "--expiry-date": true, "--value": true,
	}
)

// gitConfigWrite reports whether a `git config` invocation modifies git
// configuration (including `.git/config`) rather than strictly reading it.
func gitConfigWrite(words []shellWord) bool {
	return eachGitInvocation(words, func(sub string, args []shellWord) bool {
		if sub != "config" {
			return false
		}
		readOnly := false
		positionals := 0
		skipNext := false
		pastEndOfOpts := false
		for idx, w := range args {
			arg := w.text
			if skipNext {
				skipNext = false
				continue
			}
			if !pastEndOfOpts {
				if arg == "--" {
					pastEndOfOpts = true
					continue
				}
				lower := strings.ToLower(arg)
				if idx == 0 && gitConfigWriteSubcommands[lower] {
					return true
				}
				if idx == 0 && gitConfigReadSubcommands[lower] {
					readOnly = true
					continue
				}
				if gitConfigWriteFlags[lower] {
					return true
				}
				if gitConfigReadFlags[lower] {
					readOnly = true
					continue
				}
				if gitConfigOptionsWithValue[lower] {
					skipNext = true
					continue
				}
				if strings.HasPrefix(arg, "-") {
					continue
				}
			}
			positionals++
		}
		return !readOnly && positionals >= 2
	})
}

// envClearsGitHooks reports whether `env -i` / `env --ignore-environment` is
// used to invoke git, which would strip the managed GIT_CONFIG_PARAMETERS.
func envClearsGitHooks(words []shellWord) bool {
	for i := 0; i < len(words); i++ {
		base := words[i].text
		if slash := strings.LastIndexAny(base, `/\`); slash >= 0 {
			base = base[slash+1:]
		}
		if base != "env" {
			continue
		}
		clears := false
		for j := i + 1; j < len(words); j++ {
			w := words[j].text
			if w == "-i" || w == "--ignore-environment" || w == "-" {
				clears = true
				continue
			}
			if strings.HasPrefix(w, "-") {
				if w == "-u" || w == "--unset" || w == "-C" || w == "--chdir" || w == "-S" || w == "--split-string" {
					j++
				}
				continue
			}
			if strings.Contains(w, "=") {
				continue
			}
			if clears && isGitWord(w) {
				// Read-only git subcommands (show, diff, log, status, whatchanged)
				// do not execute hooks and have their own argument checks.
				k := j + 1
				for k < len(words) && strings.HasPrefix(words[k].text, "-") {
					_, _, _, next := stepGitGlobalOption(words, k)
					k = next
				}
				if k < len(words) && readOnlyGitSubcommands[strings.ToLower(words[k].text)] {
					break
				}
				return true
			}
			break
		}
	}
	return false
}

// gitPlumbingBypass reports raw git plumbing subcommands that bypass
// pre-commit / pre-push verification hooks.
func gitPlumbingBypass(words []shellWord) (string, bool) {
	var hit string
	blocked := eachGitInvocation(words, func(sub string, _ []shellWord) bool {
		switch sub {
		case "update-ref", "send-pack", "commit-tree", "fast-import":
			hit = sub
			return true
		}
		return false
	})
	return hit, blocked
}

func (g CommandGate) noteHardRules(d Decision) Decision {
	if !g.HardRules {
		d.Degraded = append(d.Degraded, "policy.hard_rules.disabled")
	}
	return d
}

// liveSubstitutions returns the inner text of every command substitution sh
// would execute in this line: $( … ), a legacy backtick span, and the process
// substitutions <( … ) and >( … ).
//
// Substitutions inside single quotes are data; inside double quotes they are
// live, which is why the quote state is tracked here rather than delegated to
// a pre-pass. Arithmetic expansions `$(( … ))` are descended into rather than
// skipped: a substitution nested inside one executes, so its contents are
// scanned by this same function. An unterminated span is an error, not an
// empty list — a scanner that lost track of where code ends must refuse
// rather than guess.
func liveSubstitutions(command string) ([]string, error) {
	return liveSubstitutionsAt([]rune(command), 0)
}

// errNestedTooDeep reports arithmetic expansions nested past the analysis
// limit. It is its own error so the redirect scan can answer with opacity — a
// recorded refusal — rather than an error that unwinds past the decision.
var errNestedTooDeep = errors.New("arithmetic expansion nested beyond the analysis limit")

// liveSubstitutionsAt is liveSubstitutions over text already converted to
// runes, at a nesting depth of arithmetic expansions.
//
// Descending into `$(( … ))` re-scans the inner text, and an input that nests
// them re-scanned the remainder once per level — quadratic in a length the
// caller controls (a 125 KB line took 21 s to refuse). The descent is capped at
// maxSubstitutionDepth, the bound the rest of the ladder recurses to, and a
// span nested past it is reported as unreadable, which every caller turns into
// a hard refusal. Nothing legitimate nests arithmetic that deep.
func liveSubstitutionsAt(runes []rune, depth int) ([]string, error) {
	var spans []string
	n := len(runes)
	quote := rune(0)
	i := 0
	for i < n {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			quote = nq
			i = next
			continue
		}
		// Only the unquoted state and the "…" state reach here, and both are
		// live: sh executes $( … ) and ` … ` inside double quotes.
		r := runes[i]
		switch {
		case r == '`':
			text, next, err := scanBacktickSpan(runes, i)
			if err != nil {
				return nil, err
			}
			spans = append(spans, text)
			i = next
		case r == '$' && i+2 < n && runes[i+1] == '(' && runes[i+2] == '(':
			inner, next, ok := scanArithmetic(runes, i)
			if !ok {
				return nil, fmt.Errorf("unterminated arithmetic expansion")
			}
			// Descended into, not skipped: a substitution nested in here runs,
			// and one this scanner does not report is one the ladder never
			// judges. See scanArithmetic.
			if depth >= maxSubstitutionDepth {
				return nil, errNestedTooDeep
			}
			nested, err := liveSubstitutionsAt([]rune(inner), depth+1)
			if err != nil {
				return nil, err
			}
			spans = append(spans, nested...)
			i = next
		case r == '$' && i+1 < n && runes[i+1] == '(':
			text, next, err := scanParenSpan(runes, i+1)
			if err != nil {
				return nil, err
			}
			spans = append(spans, text)
			i = next
		// Process substitution, unlike $( … ) and ` … `, is not performed
		// inside double quotes: `echo "<(echo hi)"` prints the text, and
		// `>"<(>0)"` creates a file actually named `<(>0)`. Both measured
		// against bash rather than recalled. Guarding on the unquoted state is
		// what keeps this scanner and redirectTargets describing the same
		// string — without it this half reported a live substitution where the
		// other half correctly saw a filename, and two answers about one line
		// is the defect this pairing exists to catch.
		case quote == 0 && (r == '<' || r == '>') && i+1 < n && runes[i+1] == '(':
			text, next, err := scanParenSpan(runes, i+1)
			if err != nil {
				return nil, err
			}
			spans = append(spans, text)
			i = next
		default:
			i++
		}
	}
	return spans, nil
}

// isShellCommentBoundary reports whether a rune immediately preceding an
// unquoted '#' starts a new shell word so '#' introduces a comment rather than
// being part of an ordinary word (like `foo#bar` or `16#ff`).
func isShellCommentBoundary(r rune) bool {
	switch r {
	case ' ', '\t', '\n', '\r', ';', '|', '&', '(', ')':
		return true
	}
	return false
}

// scanParenSpan reads from the opening parenthesis at position open to its
// matching close, honouring nested parentheses, shell quoting/escapes, `#`
// comments at word boundaries, and nested substitutions inside double quotes.
// It returns the inner text and the index one past the closing parenthesis.
func scanParenSpan(runes []rune, open int) (string, int, error) {
	n := len(runes)
	if open >= n || runes[open] != '(' {
		return "", 0, fmt.Errorf("unterminated $( substitution")
	}
	depth := 1
	quote := rune(0)
	for j := open + 1; j < n; {
		if next, nq, handled := shellQuoteStep(runes, j, quote); handled {
			quote = nq
			j = next
			continue
		}
		r := runes[j]
		if quote != 0 {
			// Only the "…" state reaches here. Consume nested substitutions
			// so quotes inside them stay isolated from the outer double quote.
			switch {
			case r == '$' && j+2 < n && runes[j+1] == '(' && runes[j+2] == '(':
				_, next, ok := scanArithmetic(runes, j)
				if !ok {
					return "", 0, fmt.Errorf("unterminated arithmetic expansion")
				}
				j = next
			case r == '$' && j+1 < n && runes[j+1] == '(':
				_, next, err := scanParenSpan(runes, j+1)
				if err != nil {
					return "", 0, err
				}
				j = next
			case r == '`':
				_, next, err := scanBacktickSpan(runes, j)
				if err != nil {
					return "", 0, err
				}
				j = next
			default:
				j++
			}
			continue
		}
		switch {
		case r == '#' && (j == open+1 || isShellCommentBoundary(runes[j-1])):
			for j < n && runes[j] != '\n' {
				j++
			}
		case r == '`':
			_, next, err := scanBacktickSpan(runes, j)
			if err != nil {
				return "", 0, err
			}
			j = next
		case r == '(':
			depth++
			j++
		case r == ')':
			depth--
			if depth == 0 {
				return string(runes[open+1 : j]), j + 1, nil
			}
			j++
		default:
			j++
		}
	}
	return "", 0, fmt.Errorf("unterminated $( substitution")
}

// scanBacktickSpan reads from the opening backtick at position open to its
// matching close, honouring the backslash escapes sh allows inside a legacy
// substitution. It returns the inner text and the index one past the closing
// backtick. An unterminated span is an error: a scanner that lost track of
// where code ends must refuse rather than guess.
func scanBacktickSpan(runes []rune, open int) (string, int, error) {
	for j := open + 1; j < len(runes); j++ {
		switch runes[j] {
		case '\\':
			j++
		case '`':
			return string(runes[open+1 : j]), j + 1, nil
		}
	}
	return "", 0, fmt.Errorf("unterminated backtick substitution")
}

// scanArithmetic consumes a $(( … )) span. It returns the text between the
// opening `$((` and the closing `))`, the index one past the span, and whether
// the span closed at all; anything that does not close as arithmetic is
// reported so the caller can refuse rather than misparse.
//
// The inner text is returned rather than discarded, and that is the whole
// point of this function. Arithmetic is not the inert construct it looks like:
// `echo $(( $(touch f)0 ))` runs touch. A command substitution nested inside an
// arithmetic expansion executes exactly as it would outside one, and so does
// one in an array subscript — `$(( a[$(cmd)] ))`. Both measured against sh and
// bash rather than recalled. This scanner used to skip the whole span on the
// stated ground that arithmetic "cannot execute commands", which meant the
// ladder judged `echo` and never saw the touch: a command denied on its own
// was allowed by wrapping it in two parentheses.
//
// What arithmetic cannot do is reach code through a variable. `x='$(cmd)';
// echo $(( x ))` is a syntax error in sh and bash alike — operand expected —
// so every execution path in here is lexically present in the text, and
// descending into that text is sufficient. Refusing the construct outright,
// which is the other available answer, would break `$(( i + 1 ))` for no gain.
//
// Quotes are tracked while counting parentheses, because `$(( $(echo "(") ))`
// otherwise closes the span in the wrong place — and a span that ends in the
// wrong place hands its caller the wrong contents, which is worse than not
// looking at all.
func scanArithmetic(runes []rune, start int) (string, int, bool) {
	n := len(runes)
	if start+2 >= n || runes[start] != '$' || runes[start+1] != '(' || runes[start+2] != '(' {
		return "", 0, false
	}
	depth := 2
	quote := rune(0)
	for j := start + 3; j < n; {
		if next, nq, handled := shellQuoteStep(runes, j, quote); handled {
			quote = nq
			j = next
			continue
		}
		r := runes[j]
		if quote != 0 {
			switch {
			case r == '$' && j+2 < n && runes[j+1] == '(' && runes[j+2] == '(':
				_, next, ok := scanArithmetic(runes, j)
				if !ok {
					return "", 0, false
				}
				j = next
			case r == '$' && j+1 < n && runes[j+1] == '(':
				_, next, err := scanParenSpan(runes, j+1)
				if err != nil {
					return "", 0, false
				}
				j = next
			case r == '`':
				_, next, err := scanBacktickSpan(runes, j)
				if err != nil {
					return "", 0, false
				}
				j = next
			default:
				j++
			}
			continue
		}
		switch {
		case r == '#' && (j == start+3 || isShellCommentBoundary(runes[j-1])):
			for j < n && runes[j] != '\n' {
				j++
			}
		case r == '`':
			_, next, err := scanBacktickSpan(runes, j)
			if err != nil {
				return "", 0, false
			}
			j = next
		case r == '(':
			depth++
			j++
		case r == ')':
			depth--
			if depth == 0 {
				// start+3 steps over `$((`; j-1 is the first of the two
				// closing parentheses. `$(())` has no inner text at all.
				if j-1 <= start+3 {
					return "", j + 1, true
				}
				return string(runes[start+3 : j-1]), j + 1, true
			}
			j++
		default:
			j++
		}
	}
	return "", 0, false
}

// hasHeredoc reports whether the command carries a heredoc introducer outside
// quotes. A heredoc body undergoes expansion yet has no statically checkable
// end — the terminator is whatever word the author chose on some following
// line — so no extraction is attempted; the construct is refused instead.
// Arithmetic contexts are skipped so `$((a << 2))` is not misread as one.
func hasHeredoc(command string) bool {
	runes := []rune(command)
	n := len(runes)
	quote := rune(0)
	i := 0
	for i < n {
		if next, nq, handled := shellQuoteStep(runes, i, quote); handled {
			quote = nq
			i = next
			continue
		}
		r := runes[i]
		if quote != 0 {
			// Only the "…" state reaches here; a << inside it is literal text.
			i++
			continue
		}
		switch {
		case r == '$' && i+2 < n && runes[i+1] == '(' && runes[i+2] == '(':
			// Skipped rather than descended into here, and only here: this
			// scanner asks whether a `<<` is a heredoc introducer or a shift
			// operator. A heredoc inside a nested substitution is reached when
			// the substitution rung extracts that text and evaluates it, which
			// runs this function again against it.
			_, next, ok := scanArithmetic(runes, i)
			if !ok {
				return false // malformed arithmetic; the substitution rung refuses it
			}
			i = next
		case r == '<' && i+1 < n && runes[i+1] == '<':
			return true
		default:
			i++
		}
	}
	return false
}

// reparsingCommandWord reports whether this single command's command word is a
// builtin that re-parses its arguments as shell code, and names it.
//
// Only the command word counts. `grep eval file` and `echo eval` mention the
// word without invoking it, and refusing those would make the rung fire on
// text rather than on behaviour — the exact defect the git-safety rules avoid
// by reading a dequoted variant rather than by matching substrings.
//
// The word is dequoted before comparison, because sh removes quotes before it
// decides what to run: `\eval`, `"eval"` and `'ev'al` all invoke the builtin.
// Leading VAR=value assignments are stepped over for the same reason — they
// precede the command word without being it.
func reparsingCommandWord(command string) (string, bool) {
	words := shellWords(command)
	for i := 0; i < len(words); i++ {
		word := words[i]
		if word.quotedHead {
			// The word begins inside quotes, so its first character is data
			// rather than syntax: `">"` is a filename and `"FOO=1"` is a
			// command named FOO=1, neither an operator nor an assignment. It
			// can still *be* the command word — sh runs `"eval"` and `\eval`
			// alike — so it is matched here before the scan stops.
			if reparsingBuiltins[word.text] {
				return word.text, true
			}
			return "", false
		}
		if isAssignmentWord(word.text) {
			continue
		}
		if operand, isRedirect := redirectionPrefix(word.text); isRedirect {
			// `> out eval …` puts the target in the next word; `2>out eval …`
			// carries it in this one. Stepping over the wrong number of words
			// is how `> out eval` read `>` as the command and stopped looking.
			if operand {
				i++
			}
			continue
		}
		// `command eval …` and `builtin eval …` reach the builtin through a
		// wrapper, so the search continues past them rather than stopping on a
		// word that is not itself the thing being run.
		if word.text == "command" || word.text == "builtin" {
			continue
		}
		if reparsingBuiltins[word.text] {
			return word.text, true
		}
		return "", false
	}
	return "", false
}

// redirectionPrefix reports whether a word is a redirection operator standing
// before the command word, and whether its target is a separate word.
func redirectionPrefix(word string) (targetIsNextWord, isRedirect bool) {
	i := 0
	for i < len(word) && word[i] >= '0' && word[i] <= '9' {
		i++
	}
	if i >= len(word) || (word[i] != '<' && word[i] != '>') {
		return false, false
	}
	for i < len(word) && (word[i] == '<' || word[i] == '>' || word[i] == '&' || word[i] == '|') {
		i++
	}
	return i == len(word), true
}

// shellWord is one word of a command line, with its quoting recorded.
type shellWord struct {
	text string
	// quotedHead reports whether the word's *first* character was produced by
	// quoting or by a backslash escape, which is the distinction sh itself
	// draws when deciding whether a word is syntax or data.
	//
	// It is the head specifically, not "any part quoted". `FOO="a b"` is an
	// assignment — the quoting is in the value — while `"FOO=1"` is a command
	// named FOO=1; `>` is an operator while `">"` is a filename. A flag set by
	// quoting anywhere in the word conflates those, and did: it read
	// `FOO="a b" eval …` as a quoted literal and stopped looking for the
	// command word.
	quotedHead bool
	// anyQuoted reports whether quoting or a backslash escape appeared anywhere
	// in the word, distinguishing shell keywords like `for` and `done` from
	// quoted command words like `"for"` or `d\one`.
	anyQuoted bool
	// expands reports whether any character sh would expand — `$`, a
	// backtick, `{`, `}`, `*`, `?`, `[` — appears where sh expands it: outside
	// single quotes and not backslash-escaped (inside double quotes only `$`
	// and the backtick do). `'*.go'` is a literal; `*.go` is a glob.
	expands bool
	// ansiC reports whether an unquoted `$` is immediately followed by a
	// quote (`$'.env'`, `$"x"`). The scan drops the quote like any other, so
	// the text reads `$.env`; sh decodes the escapes inside `$'…'` and the
	// scan does not, so the value the command is handed is not the text. The
	// operand rungs treat such a word as computed (computedOperand).
	ansiC bool
	// bareExpands reports whether an expansion character appears outside any
	// quotes. An unquoted expansion is word-split and globbed by sh, so one
	// word of text may be several words at run time; an expansion wholly
	// inside double quotes is always exactly one.
	bareExpands bool
}

type shellWordSpan struct {
	shellWord
	raw string
}

// shellWords splits a command line into the words sh would produce, honouring
// quotes and backslash escapes and performing no expansion. A backslash before
// a newline, outside single quotes, is a line continuation and is removed, as
// sh removes it: `rev\<newline>iew` is the word `review`.
//
// strings.Fields is not a substitute, and using it here was a defect this
// function exists to fix: it split `FOO="a b" eval "…"` into four pieces, the
// second of which (`b"`) is neither an assignment nor a command, so the scan
// concluded the command word was not eval and stopped. Quoting is precisely how
// a shell word holds a space, so a word splitter that does not read quotes is
// answering a different question from the one sh asks.
func shellWords(command string) []shellWord {
	spans := scanShellWords(command)
	words := make([]shellWord, len(spans))
	for i, sp := range spans {
		words[i] = sp.shellWord
	}
	return words
}

func scanShellWords(command string) []shellWordSpan {
	var spans []shellWordSpan
	var cur, raw strings.Builder
	started, quotedHead, anyQuoted, expands, ansiC, bareExpands := false, false, false, false, false, false
	quote := rune(0)
	runes := []rune(command)
	flush := func() {
		if !started {
			return
		}
		spans = append(spans, shellWordSpan{
			shellWord: shellWord{text: cur.String(), quotedHead: quotedHead, anyQuoted: anyQuoted, expands: expands, ansiC: ansiC, bareExpands: bareExpands},
			raw:       raw.String(),
		})
		cur.Reset()
		raw.Reset()
		started, quotedHead, anyQuoted, expands, ansiC, bareExpands = false, false, false, false, false, false
	}
	for i := 0; i < len(runes); i++ {
		r := runes[i]
		switch {
		case quote != '\'' && quote != ansiCQuote && r == '\\' && i+1 < len(runes) && runes[i+1] == '\n':
			// Line continuation: both characters vanish.
			i++
		case quote == 0 && r == '\\' && i+1 < len(runes):
			quotedHead = quotedHead || !started
			anyQuoted = true
			raw.WriteRune(r)
			raw.WriteRune(runes[i+1])
			cur.WriteRune(runes[i+1])
			i++
			started = true
		case quote == 0 && r == '$' && i+1 < len(runes) && (runes[i+1] == '\'' || runes[i+1] == '"'):
			expands = true
			bareExpands = true
			ansiC = true
			anyQuoted = true
			raw.WriteRune(r)
			raw.WriteRune(runes[i+1])
			cur.WriteRune(r)
			if runes[i+1] == '\'' {
				quote = ansiCQuote
			} else {
				quote = '"'
			}
			started = true
			i++
		case quote == 0 && (r == '\'' || r == '"'):
			quotedHead = quotedHead || !started
			anyQuoted = true
			raw.WriteRune(r)
			quote = r
			started = true
		case quote == ansiCQuote && r == '\\' && i+1 < len(runes):
			raw.WriteRune(r)
			raw.WriteRune(runes[i+1])
			cur.WriteRune(r)
			cur.WriteRune(runes[i+1])
			i++
		case quote == ansiCQuote && r == '\'':
			raw.WriteRune(r)
			quote = 0
		case quote != 0 && r == quote:
			raw.WriteRune(r)
			quote = 0
		case quote == '"' && r == '\\' && i+1 < len(runes) &&
			(runes[i+1] == '"' || runes[i+1] == '\\' || runes[i+1] == '$' || runes[i+1] == '`'):
			raw.WriteRune(r)
			raw.WriteRune(runes[i+1])
			cur.WriteRune(runes[i+1])
			i++
		case quote != 0:
			if quote == '"' && (r == '$' || r == '`') {
				expands = true
			}
			raw.WriteRune(r)
			cur.WriteRune(r)
		case r == ' ' || r == '\t' || r == '\n' || r == '\r':
			flush()
		default:
			if strings.ContainsRune("$`{}*?[", r) {
				expands = true
				bareExpands = true
			}
			raw.WriteRune(r)
			cur.WriteRune(r)
			started = true
		}
	}
	flush()
	return spans
}

// reparsingBuiltins are the command words whose arguments become shell code
// only at run time.
//
// `eval` is the whole set, and the boundary is deliberate. This rung refuses
// code that is *inline in the line being judged* — text the gate holds and
// cannot interpret. Running a script that lives on disk (`sh x.sh`, `make`,
// `pytest`) is a different problem and is not addressed here: the code is not
// in this string at all, so no reading of this string could catch it, and
// refusing the command words that do it would deny every test runner while
// leaving the capability one rename away. That boundary is documented in
// docs/POLICY_AND_SAFETY.md rather than left implicit here.
var reparsingBuiltins = map[string]bool{"eval": true}

// isAssignmentWord reports whether a word is a NAME=value prefix rather than
// the command word.
func isAssignmentWord(word string) bool {
	eq := strings.Index(word, "=")
	if eq <= 0 {
		return false
	}
	for i, r := range word[:eq] {
		if r == '_' || unicode.IsLetter(r) {
			continue
		}
		if i > 0 && unicode.IsDigit(r) {
			continue
		}
		return false
	}
	return true
}

// shellDequote removes quote characters the way sh concatenates their content:
// '…' contributes literally, "…" contributes everything except the quotes and
// escapes, and an escaped character contributes itself. An unterminated quote
// contributes the rest of the line as data. The result is what the shell would
// hand a single command after quote removal — the reading safety rules must
// also see, because quoting exists precisely to hide characters from naive
// substring checks.
func shellDequote(s string) string {
	var b strings.Builder
	runes := []rune(s)
	for i := 0; i < len(runes); i++ {
		r := runes[i]
		switch r {
		case '\\':
			if i+1 < len(runes) {
				b.WriteRune(runes[i+1])
				i++
			}
		case '$':
			if i+1 < len(runes) && runes[i+1] == '\'' {
				j := i + 2
				for ; j < len(runes); j++ {
					if runes[j] == '\\' && j+1 < len(runes) {
						b.WriteRune(runes[j+1])
						j++
						continue
					}
					if runes[j] == '\'' {
						break
					}
					b.WriteRune(runes[j])
				}
				if j >= len(runes) {
					return b.String()
				}
				i = j
				continue
			}
			b.WriteRune(r)
		case '\'':
			// Scan for the closing quote in rune space. IndexRune on a
			// re-encoded substring returns a BYTE offset, and mixing the two
			// desyncs on the first multibyte character — found by the chain
			// fuzzer as a slice-bounds panic on input like 'ααααααα'.
			close := -1
			for j := i + 1; j < len(runes); j++ {
				if runes[j] == '\'' {
					close = j
					break
				}
			}
			if close < 0 {
				b.WriteString(string(runes[i+1:]))
				return b.String()
			}
			b.WriteString(string(runes[i+1 : close]))
			i = close
		case '"':
			j := i + 1
			for ; j < len(runes); j++ {
				if runes[j] == '\\' && j+1 < len(runes) && (runes[j+1] == '"' || runes[j+1] == '\\') {
					b.WriteRune(runes[j+1])
					j++
					continue
				}
				if runes[j] == '"' {
					break
				}
				b.WriteRune(runes[j])
			}
			if j >= len(runes) {
				return b.String()
			}
			i = j
		default:
			b.WriteRune(r)
		}
	}
	return b.String()
}

// clipForReason bounds model-authored text quoted into a decision's Reason,
// which travels into logs, transcripts and the TUI. Cut on a rune boundary.
func clipForReason(s string) string {
	const limit = 120
	if len(s) <= limit {
		return s
	}
	cut := limit
	for cut > 0 && !utf8.RuneStart(s[cut]) {
		cut--
	}
	return s[:cut] + "…"
}

// devToolDirs are the directory names a repo-local dev CLI is installed under.
// Matched exactly: a case-insensitive comparison let /tmp/x/BIN/dev through on
// a case-sensitive filesystem where that is a different directory entirely.
var devToolDirs = map[string]bool{"bin": true, "scripts": true, "Scripts": true}

// devVenvDirs are the virtualenv roots whose bin/ (Scripts/ on Windows) holds
// the installed `dev` console script.
var devVenvDirs = map[string]bool{".venv": true, "venv": true}

// NormalizeAllowlistCommand collapses the forms an allowlist would otherwise
// miss: path-prefixed dev binaries, `uv run --project X` wrappers, and trailing
// shell redirections.
//
// Normalisation is a claim that two spellings name the same program, and the
// executed string is the un-normalised one — so every spelling accepted here
// is a spelling that inherits `dev`'s allowlist entries. It used to accept any
// token whose basename folded to "dev" under a parent folding to "bin" or
// "scripts", which made `/tmp/attacker/bin/dev status`,
// `../../../../tmp/attacker/bin/dev status`, `attacker/scripts/dev run-cmd …`
// and `/tmp/x/bin/DEV status` all read as the repo's own CLI. What is accepted
// now is only what the harness can attribute to this working tree:
//
//   - a bare `dev`/`devcouncil` token resolved off PATH;
//   - a relative `bin/dev` or `scripts/dev` directly beneath the working
//     directory — the repo's own tool directories;
//   - a `…/.venv/bin/dev` (or venv/, or Scripts/ on Windows) layout, the shape
//     a project virtualenv install actually produces.
//
// Anything with a `..` component is refused outright: a path that can climb out
// of the tree cannot be attributed to it. A backslash is likewise not treated
// as a separator — the gate hands these lines to `sh`, where `\` escapes the
// next character rather than descending a directory, so reading `x\bin\dev` as
// a path laundered a token sh never resolves as `dev` at all.
//
// An ABSOLUTE `…/.venv/bin/dev` is the one spelling that cannot be judged from
// the command alone: `/repo/.venv/bin/dev` and `/tmp/attacker/.venv/bin/dev`
// have the same shape, and only one of them is this tree's. That is what
// NormalizeAllowlistCommandInRoot's root argument decides. This entry point
// keeps the old signature for callers with no root to give, and answers the
// question the only way an unknown root permits: no absolute path is this
// repository's, so none is laundered into a bare `dev`. Fail closed — a
// spelling that is refused here is a spelling that must be spelled out in the
// allowlist, which is a nuisance; a spelling wrongly accepted here is a
// foreign binary inheriting `dev`'s entries, which is not.
func NormalizeAllowlistCommand(command string) string {
	return NormalizeAllowlistCommandInRoot(command, "")
}

// NormalizeAllowlistCommandInRoot is NormalizeAllowlistCommand with the working
// tree named, so an absolute path to this repository's own virtualenv `dev` is
// distinguishable from a foreign one at the same layout.
//
// root must be absolute; anything else is treated as no root at all, because a
// relative root cannot decide containment for an absolute token and guessing
// from the process's cwd would make the answer depend on where the harness
// happened to be started.
func NormalizeAllowlistCommandInRoot(command, root string) string {
	normalized := collapseSpaces(command)
	if normalized == "" {
		return normalized
	}
	for {
		stripped := redirectTailRe.ReplaceAllString(normalized, "")
		if stripped == normalized {
			break
		}
		normalized = stripped
	}
	if m := uvRunDirFlagRe.FindStringSubmatch(normalized); m != nil {
		normalized = m[1] + m[3]
	}

	tokens := strings.Fields(normalized)
	for i, token := range tokens {
		if isRepoDevBinary(token, root) {
			tokens[i] = "dev"
		}
	}
	return strings.Join(tokens, " ")
}

// insideRoot reports whether an absolute token names a path strictly beneath an
// absolute root.
//
// Slash semantics rather than filepath's, deliberately: these strings are
// handed to `sh`, which resolves "/" and nothing else, so judging them by the
// host platform's separator would judge a path the shell will never walk. A
// token equal to the root is not inside it — the root is a directory, not a
// program.
func insideRoot(root, token string) bool {
	if !strings.HasPrefix(root, "/") || !strings.HasPrefix(token, "/") {
		return false
	}
	// path.Clean cannot climb out here: isRepoDevBinary has already refused
	// any token carrying a ".." component.
	cleanRoot := path.Clean(root)
	cleanToken := path.Clean(token)
	if cleanRoot == "/" {
		return cleanToken != "/"
	}
	return strings.HasPrefix(cleanToken, cleanRoot+"/")
}

// isRepoDevBinary reports whether a token names this repo's own dev CLI in a
// spelling the gate can attribute to the working tree. See
// NormalizeAllowlistCommand for why the answer has to be this narrow.
func isRepoDevBinary(token, root string) bool {
	if strings.ContainsRune(token, '\\') {
		return false
	}
	parts := strings.Split(token, "/")
	absolute := parts[0] == "" && len(parts) > 1
	var comps []string
	for _, p := range parts {
		switch p {
		case "..":
			// The path can leave the working tree, so it is not this repo's.
			return false
		case "", ".":
			// Empty from a leading, trailing or doubled separator; "." is the
			// working directory itself.
		default:
			comps = append(comps, p)
		}
	}
	if len(comps) == 0 || !devBinaries[comps[len(comps)-1]] {
		return false
	}
	switch {
	case len(comps) == 1:
		// A bare name resolved off PATH — but "/dev" is the device directory,
		// not a program.
		return !absolute
	case len(comps) == 2:
		return !absolute && devToolDirs[comps[0]]
	default:
		if !devVenvDirs[comps[len(comps)-3]] || !devToolDirs[comps[len(comps)-2]] {
			return false
		}
		if !absolute {
			// Relative, no "..": it resolves beneath the working directory,
			// which is this tree.
			return true
		}
		// Absolute, so the layout alone proves nothing — /tmp/attacker/.venv/
		// bin/dev has exactly the shape a project virtualenv produces. Only
		// containment in the tree this gate was built for makes it this
		// repository's, and an unknown root cannot establish that.
		return insideRoot(root, token)
	}
}

func matchesEither(mt matching, patterns []string, normalized, raw string) bool {
	// Two questions, one per form, instead of two per pattern: "some pattern
	// matches either form" is the same OR.
	return mt.any(patterns, normalized) || mt.any(patterns, raw)
}

func collapseSpaces(s string) string { return strings.Join(strings.Fields(s), " ") }
