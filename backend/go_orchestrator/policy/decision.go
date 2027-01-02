// Package policy is the harness's port of DevCouncil's write gate.
//
// The Python engine returns allow/warn/deny plus a prose reason. That is not
// enough to build an override seam on, because a caller cannot tell which
// denials may be overridden and by whom. This port keeps the same decision
// ladder and the same outcomes, and adds two fields the override seam needs:
// a stable RuleID, and a Severity that says whether the rule is negotiable.
//
// The severity classification is not invented. It follows the ladder's own
// structure: the rules that fire before a task is even consulted protect the
// repository and the credentials in it, and no task scope can authorise them.
// The rules that fire after are statements about *this task's declared scope*,
// and the deny message for the commonest one already names the remedy — the
// task's owner widens its planned files (scopeRemedy in file.go).
package policy

// Action is the outcome of a policy evaluation.
type Action string

const (
	Allow Action = "allow"
	Warn  Action = "warn"
	Deny  Action = "deny"
)

// Severity says whether a denial is negotiable.
type Severity string

const (
	// Hard denials protect the repository, its credentials, and the gate's own
	// configuration. No grant, from any authority, clears one.
	Hard Severity = "hard"
	// Soft denials are statements about the current task's declared scope. A
	// human — or, for some rules, the agent itself — may grant an exception.
	Soft Severity = "soft"
	// Warn outcomes already allow; severity records that a note was attached.
	WarnSeverity Severity = "warn"
	// None is the severity of an allow.
	None Severity = "none"
)

// RuleID names the rung of the ladder that decided. Stable across releases,
// because grants reference rules by ID.
type RuleID string

const (
	RuleNone               RuleID = ""
	RuleMalformedPath      RuleID = "path.malformed"
	RuleOutsideRoot        RuleID = "path.outside_root"
	RuleSecretPath         RuleID = "path.secret"
	RuleRestrictedPath     RuleID = "path.restricted"
	RuleNoTask             RuleID = "task.absent"
	RuleForbiddenChange    RuleID = "task.forbidden_change"
	RuleOrgForbiddenChange RuleID = "org.forbidden_change"
	RuleUnplannedScope     RuleID = "scope.unplanned"
	RuleReadOnly           RuleID = "scope.read_only"
	RuleOperation          RuleID = "scope.operation"
	RuleProtectedWrite     RuleID = "path.protected_write"

	// Command rules.
	RuleCommandEmpty          RuleID = "command.empty"
	RuleCommandNoLease        RuleID = "command.no_lease"
	RuleCommandNotAllowed     RuleID = "command.not_allowed"
	RuleCommandBypassFlag     RuleID = "command.bypass_flag" // --no-verify, -n, --no-gpg-sign, core.hooksPath, git config writes, GIT_CONFIG_PARAMETERS, raw plumbing
	RuleCommandForcePush      RuleID = "command.force_push"
	RuleCommandRemotePush     RuleID = "command.remote_push"
	RuleCommandProtectedReset RuleID = "command.protected_reset"
	RuleCommandProtectedPush  RuleID = "command.protected_branch_push"
	// Substitution and heredoc refusals are structural, not behavioural: the
	// ladder judges a command line by reading it, and both constructs carry
	// code the reading cannot see. They are Hard for the same reason the
	// splitter treats every unquoted operator as a boundary — an allowlist
	// entry matched against a line whose live parts were never judged is an
	// allow that skipped the gate.
	RuleCommandSubstitution RuleID = "command.substitution"
	RuleCommandHeredoc      RuleID = "command.heredoc"
	// RuleCommandReparse is the same refusal one step further out. A heredoc
	// body and a substitution span are code the reading cannot see *yet*; an
	// `eval` argument is code the reading cannot see *at all*, because the
	// shell re-parses the string only after its own expansions have run. The
	// quotes that make `eval "echo x > .env"` a single word to this scanner
	// are exactly the quotes sh discards before parsing it as a redirection,
	// so every static reading of that line — the allowlist match, the git
	// safety rules, the redirect enumeration — is a reading of something other
	// than what runs.
	RuleCommandReparse RuleID = "command.reparse"
	// RuleCommandTooLong bounds the input to the whole ladder. Every rung
	// above reads the line — the splitter, the substitution scanner, the
	// dequoter, the redirect enumerator — and several of them recurse, so the
	// cost of deciding is a function of a length nothing was checking. A
	// megabyte-scale command line is not something anyone wrote; it is a way
	// to hand the gate an unbounded amount of work on the way to a verdict
	// that was going to be a refusal anyway.
	RuleCommandTooLong RuleID = "command.too_long"
	// RuleCommandDirectoryChange refuses a command that moves the shell's
	// working directory.
	//
	// It belongs beside the constructs above because it is the same defect in a
	// different place: the ladder's reading of the line stops describing what
	// runs. Every relative path in a command — a redirection target most of
	// all — is resolved by the gate against the working tree it judges for, and
	// by the shell against wherever the shell happens to be standing. `cd` is
	// what makes those two different. `cd ../outside && echo x > allowed.txt`
	// was judged as a write to <root>/allowed.txt, which the task permitted,
	// and performed as a write to the sibling directory's file, which nothing
	// examined. An in-tree `cd sub` is the same defect with a smaller blast
	// radius: the gate judges <root>/f and the shell writes <root>/sub/f, so
	// scope is enforced against a file nobody touched.
	//
	// Refused rather than modelled. Tracking the directory through a chain
	// would have to be exactly right about subshells, pipelines and every
	// construct that scopes a change — and a model that is nearly right about
	// where a write lands is worse than none, because it reports a precise
	// verdict about the wrong file. The working directory is a property of the
	// execution context, which the caller owns; it is not something an
	// otherwise-approved string may change underneath the gate.
	RuleCommandDirectoryChange RuleID = "command.directory_change"
	// RuleSecretRead refuses reading a path that holds credentials.
	//
	// Separate from RuleSecretPath, which is the write refusal, because the two
	// answer different questions and a log that spells them the same way cannot
	// say which one happened. Reading is the question the harness was not
	// asking at all: a write to .env was refused as path.secret while a read of
	// the same file returned its contents, and the credential scrubber — an
	// exact-value replacement over credentials this process was handed — has
	// nothing to say about a database password it has never seen. Authorising
	// the read and redacting known values are different controls; this is the
	// first one.
	RuleSecretRead RuleID = "path.secret_read"
	// RuleCommandOperandUnverifiable refuses a program the gate does not model,
	// handed a path outside the root or one the restricted list protects. The
	// argument rung knows what a few programs write; for the rest the gate
	// cannot tell a read from a write, and the paths it is certain it must
	// never let a write reach are the only ones asked about. Hard, and in the
	// unreadable class: it is a statement about the gate's reach, not about
	// what the program does, so a host that softens unreadable refusals may
	// soften it (policy.unreadable_only travels on the decision).
	RuleCommandOperandUnverifiable RuleID = "command.operand.unverifiable"
	// RuleCommandSecretRead is the same refusal for a shell command: an
	// operand or an input redirection that names a path under
	// SecretPathPatterns. `cat .env` was allowed, demoted by the posture, while
	// read_file of the same path was refused; the shell reached bytes the file
	// tools were forbidden. It is Hard so no lease, grant or posture but yolo
	// negotiates it, and it is judged on the words of the clause, so what it
	// cannot see (a script on disk, an interpreter's own argument) stays the
	// documented boundary of every rung that reads the line.
	RuleCommandSecretRead RuleID = "command.secret_read"
	// RuleCommandHarnessOnly refuses, in an agent's shell, a command whose
	// write is evidence about that agent's own work: recording the independent
	// review an llm_review acceptance criterion is discharged by
	// (`devcouncil review record`, or `dcstore review-append` underneath it).
	// An agent that could record its review could discharge a criterion by
	// asserting it had been reviewed. The harness that ran the reviewers writes
	// the record in process, and a person writes it from a terminal; neither
	// goes through this gate. Hard, so no lease, allowlist entry (`dev *`),
	// grant or posture but yolo negotiates it.
	RuleCommandHarnessOnly RuleID = "command.harness_only"
	// RuleCommandRemotePrMutation refuses remote pull-request mutations
	// (`gh pr merge`, `gh pr close`, `gh pr ready`, `gh pr reopen`, `gh pr review`,
	// `gh pr edit`, and mutating `gh api` pull-request calls) unless accompanied by
	// a verified, single-use human approval ticket. Hard, so no lease, allowlist
	// entry, grant, or posture (`dev`, `host`, `strict`) demotes it.
	RuleCommandRemotePrMutation RuleID = "command.remote_pr_mutation"
	// RuleCommandGitReadArgument refuses unmodelled git subcommands and aliases,
	// unsafe global options or GIT_* assignments on any git invocation, and
	// read-only git subcommands (diff, log, show, status, whatchanged) whose
	// arguments do more than read the working tree: an argument carrying an
	// expansion only the shell can resolve, a path outside the root or under
	// SecretPathPatterns (`git show HEAD:.env`), or an option that writes a
	// file, reads one the repository does not hold or runs a program (--output,
	// --no-index, -O). An allowlist entry like `git diff *` or `git *` admits
	// the command by its leading words, so this rung is what enforces the closed
	// git subcommand allowlist and reads the rest.
	//
	// It used to be reported as command.bypass_flag, which names the
	// verification-bypass flags; `git log -1 --format=%s "$b"` was refused as
	// one and the user was told they had tried to skip a hook. Hard, so no
	// lease, grant or posture but yolo negotiates it, and NOT in the unreadable
	// class: the rung read the argument to its end and refused what it says,
	// so a host that softens unreadable refusals must not soften this one.
	RuleCommandGitReadArgument RuleID = "command.git_read_argument"

	// RulePathEngineUnavailable and RuleCommandEngineUnavailable refuse a
	// write, read or command because the pattern engine the gate was given
	// (see Matcher) failed to answer. Their own rules, not the rung that
	// asked: an engine outage recorded as path.secret would say something
	// false about the path. Hard, because nothing was judged, so there is
	// nothing a grant could be scoped to. A command whose judging was not
	// finished in the time it may take (see LineTime) is refused by the second.
	RulePathEngineUnavailable    RuleID = "path.engine_unavailable"
	RuleCommandEngineUnavailable RuleID = "command.engine_unavailable"

	// Capability rules govern non-shell external capabilities (MCP tools,
	// MCP resources, Open Plugins) evaluated without shell command-chain
	// parsing.
	RuleCapabilityMalformed         RuleID = "capability.malformed"
	RuleCapabilityNoLease           RuleID = "capability.no_lease"
	RuleCapabilityNotAllowed        RuleID = "capability.not_allowed"
	RuleCapabilityEngineUnavailable RuleID = "capability.engine_unavailable"
)

// severities is the authoritative classification. A rule absent from this map
// is treated as Hard: a new rule is un-overridable until someone decides
// otherwise, which is the fail-closed direction.
var severities = map[RuleID]Severity{
	RuleMalformedPath:      Hard,
	RuleOutsideRoot:        Hard,
	RuleSecretPath:         Hard,
	RuleRestrictedPath:     Hard,
	RuleNoTask:             Soft,
	RuleForbiddenChange:    Soft,
	RuleOrgForbiddenChange: Hard,
	RuleUnplannedScope:     Soft,
	RuleReadOnly:           Soft,
	RuleOperation:          Soft,
	RuleProtectedWrite:     WarnSeverity,

	// An empty command has nothing to grant, so it is closed rather than
	// negotiable. The three git-safety rules protect the verification gates
	// themselves: an unsigned commit or a force push can erase the evidence
	// the whole system reasons about, and no scope decision authorises that.
	// (--no-verify, which skips the repository's own hooks, is allowed by owner
	// decision; see gitSafetyVariant.)
	RuleCommandEmpty:                Hard,
	RuleCommandBypassFlag:           Hard,
	RuleCommandForcePush:            Hard,
	RuleCommandRemotePush:           Soft,
	RuleCommandProtectedReset:       Hard,
	RuleCommandProtectedPush:        WarnSeverity,
	RuleCommandNoLease:              Soft,
	RuleCommandNotAllowed:           Soft,
	RuleCommandSubstitution:         Hard,
	RuleCommandHeredoc:              Hard,
	RuleCommandReparse:              Hard,
	RuleCommandTooLong:              Hard,
	RuleCommandDirectoryChange:      Hard,
	RuleSecretRead:                  Hard,
	RuleCommandSecretRead:           Hard,
	RuleCommandHarnessOnly:          Hard,
	RuleCommandRemotePrMutation:     Hard,
	RuleCommandGitReadArgument:      Hard,
	RuleCommandOperandUnverifiable:  Hard,
	RulePathEngineUnavailable:       Hard,
	RuleCommandEngineUnavailable:    Hard,
	RuleCapabilityMalformed:         Hard,
	RuleCapabilityNoLease:           Soft,
	RuleCapabilityNotAllowed:        Soft,
	RuleCapabilityEngineUnavailable: Hard,
}

// Subject says what a rule's Target names: a path on disk, or a shell command.
//
// It exists because the override seam has one entry point and two kinds of
// subject, and the seam had no way to tell them apart. A command block was
// reported with the command text in Target, the recovery advice handed that
// text to the caller under the argument name "path", and the override handler
// evaluated it as a file write. The result was the worst available outcome: an
// agent that asked to be allowed to run a command was told "granted" for
// scope.unplanned — a rule it had not hit — the command string was appended to
// the task's planned files for the rest of its life, and the command was still
// blocked on the retry. Nothing in the exchange said so.
//
// Classifying the subject on the rule is what makes that unrepresentable. The
// rule is the one thing both the decision and the recovery already carry, and
// it is decided here, beside the severity, so a new rule cannot be added with a
// severity and no subject — TestEveryClassifiedRuleHasASubject fails if it is.
type Subject string

const (
	// SubjectPath means Target is a repository-relative path.
	SubjectPath Subject = "path"
	// SubjectCommand means Target is a shell command line.
	SubjectCommand Subject = "command"
	// SubjectCapability means Target is a structured external capability (MCP tool, resource, or Open Plugin).
	SubjectCapability Subject = "capability"
)

// subjects classifies every rule that severities classifies. The two maps are
// pinned to the same key set by test, so the pairing cannot drift.
var subjects = map[RuleID]Subject{
	RuleMalformedPath:      SubjectPath,
	RuleOutsideRoot:        SubjectPath,
	RuleSecretPath:         SubjectPath,
	RuleRestrictedPath:     SubjectPath,
	RuleNoTask:             SubjectPath,
	RuleForbiddenChange:    SubjectPath,
	RuleOrgForbiddenChange: SubjectPath,
	RuleUnplannedScope:     SubjectPath,
	RuleReadOnly:           SubjectPath,
	RuleOperation:          SubjectPath,
	RuleProtectedWrite:     SubjectPath,

	RuleCommandEmpty:               SubjectCommand,
	RuleCommandNoLease:             SubjectCommand,
	RuleCommandNotAllowed:          SubjectCommand,
	RuleCommandBypassFlag:          SubjectCommand,
	RuleCommandForcePush:           SubjectCommand,
	RuleCommandRemotePush:          SubjectCommand,
	RuleCommandProtectedReset:      SubjectCommand,
	RuleCommandProtectedPush:       SubjectCommand,
	RuleCommandSubstitution:        SubjectCommand,
	RuleCommandHeredoc:             SubjectCommand,
	RuleCommandReparse:             SubjectCommand,
	RuleCommandTooLong:             SubjectCommand,
	RuleCommandDirectoryChange:     SubjectCommand,
	RuleCommandGitReadArgument:     SubjectCommand,
	RuleCommandOperandUnverifiable: SubjectCommand,

	RuleSecretRead:              SubjectPath,
	RuleCommandSecretRead:       SubjectCommand,
	RuleCommandHarnessOnly:      SubjectCommand,
	RuleCommandRemotePrMutation: SubjectCommand,

	RulePathEngineUnavailable:       SubjectPath,
	RuleCommandEngineUnavailable:    SubjectCommand,
	RuleCapabilityMalformed:         SubjectCapability,
	RuleCapabilityNoLease:           SubjectCapability,
	RuleCapabilityNotAllowed:        SubjectCapability,
	RuleCapabilityEngineUnavailable: SubjectCapability,
}

// SubjectOf returns what a rule's Target names.
//
// An unclassified rule is reported as a path, which is the same direction
// SeverityOf defaults in: a rule this code does not know is also Hard, so it is
// never overridable and no recovery is ever routed for it. The parity test is
// what keeps that reasoning true rather than merely stated.
func SubjectOf(rule RuleID) Subject {
	if s, ok := subjects[rule]; ok {
		return s
	}
	return SubjectPath
}

// RuleKnown reports whether this is a rule the engine declares.
//
// It exists so a caller that receives a rule name from outside — the override
// seam takes one from the model — can refuse an unrecognised one instead of
// guessing. Guessing is not neutral: an unknown name falls to the path subject,
// which would hand it to the file gate, and the file gate's own soft rules are
// agent-grantable. That is the whole shape of the defect this classification
// closes, reachable again through a typo.
func RuleKnown(rule RuleID) bool {
	_, ok := severities[rule]
	return ok
}

// IsCommandRule reports whether this rule decided about a shell command.
func IsCommandRule(rule RuleID) bool { return SubjectOf(rule) == SubjectCommand }

// IsCapabilityRule reports whether this rule decided about an external capability.
func IsCapabilityRule(rule RuleID) bool { return SubjectOf(rule) == SubjectCapability }

// unreadableRules refuse a command line because the ladder could not read it to
// the end — not because of anything it read. They are hard for the reason given
// beside each rule above, and they rank below every other hard refusal: when a
// line holds both, the one about what the line does is reported, so a refusal
// about the gate's own reach can never hide a force push.
var unreadableRules = map[RuleID]bool{
	RuleCommandDirectoryChange: true,
	RuleCommandHeredoc:         true,
	RuleCommandSubstitution:    true,
	RuleCommandReparse:         true,

	RuleCommandOperandUnverifiable: true,
}

// IsUnreadableRule reports whether a rule refuses a line for the gate's own
// inability to read it rather than for what it does.
func IsUnreadableRule(rule RuleID) bool { return unreadableRules[rule] }

// agentGrantable lists the rules an agent may clear for itself by default,
// within its own lease scope and under the agent TTL ceiling.
//
// Only file-scope rules qualify, and they are the ones DevCouncil already tells
// the agent to resolve by widening scope: touching a file the plan did not
// enumerate. Everything else encodes a decision someone else made on purpose —
// a file the planner marked read-only, a path the plan forbade, work attempted
// with no lease at all — and an agent overruling those is an agent editing its
// own instructions.
//
// RuleCommandNotAllowed is deliberately absent, and that is a divergence from
// the incumbent worth stating: DevCouncil's task model carries
// `agent_appended_allowed_commands`, so an agent there can widen its own
// command allowlist. The asymmetry is intentional. An unplanned file write is
// still bounded by every rung of the ladder above it, and by the verifier that
// reads the diff afterwards. An arbitrary command has no second gate — it is
// the mechanism the other gates are enforced through. Operators who want the
// incumbent's behaviour enable it explicitly with grants.agent.allow_commands,
// which is a flag rather than a default so the choice is visible in the run
// report.
var agentGrantable = map[RuleID]bool{
	RuleUnplannedScope: true,
	RuleProtectedWrite: true,
}

// SeverityOf returns a rule's severity, defaulting to Hard for unknown rules.
func SeverityOf(rule RuleID) Severity {
	if s, ok := severities[rule]; ok {
		return s
	}
	return Hard
}

// AgentGrantable reports whether an agent may clear this rule for itself.
func AgentGrantable(rule RuleID) bool { return agentGrantable[rule] }

// Decision is one policy outcome.
type Decision struct {
	Action   Action   `json:"action"`
	Rule     RuleID   `json:"rule"`
	Severity Severity `json:"severity"`
	Reason   string   `json:"reason"`
	Target   string   `json:"target"`
	TaskID   string   `json:"task_id,omitempty"`

	// Degraded names checks that could not run. A decision reached without the
	// repo map is not the same decision as one reached with it, and the caller
	// must be able to tell. Empty means every check ran.
	Degraded []string `json:"degraded,omitempty"`

	// Demoted records that a gate mode downgraded this outcome, naming the flag
	// responsible. An allow produced by policy.file.mode=advisory is not the
	// same as an allow produced by the rules passing.
	Demoted string `json:"demoted,omitempty"`

	// GrantID and GrantedBy are set when an override cleared a soft block. An
	// overridden decision reports Allow, but never looks like a clean allow.
	GrantID   string `json:"grant_id,omitempty"`
	GrantedBy string `json:"granted_by,omitempty"`

	// Widened names the path pattern that authorised this write when the
	// pattern came from scope an executor appended to its own task, rather than
	// from the plan the task was created with.
	//
	// It exists because the durable half of the override seam would otherwise
	// launder a self-grant into a plan. A grant expires and is visible in the
	// ledger for as long as the process lives; scope written into the task
	// outlives both, and every later write against it would report as an
	// ordinary planned write — in this run and in every run afterwards. The
	// widening is recorded on the decision so that never happens.
	Widened string `json:"widened,omitempty"`

	// secondReading is AddedBySecondReading's.
	secondReading bool
}

// AddedBySecondReading reports whether d is a refusal that only another reading of the
// line gives, one with its comments read as a shell reads them or a shell parser's. It
// says nothing of the line as the rules read it first, so it must not take the place of
// what is said of that.
func (d Decision) AddedBySecondReading() bool { return d.secondReading }

// Blocked reports whether the decision stops the operation.
func (d Decision) Blocked() bool { return d.Action == Deny }

// BlockStrength orders decisions by how firmly they stop the operation, so two
// verdicts about one subject can be merged without either being lost.
//
// It lives here rather than in either caller because both the harness gate and
// the serve plane have the same reconciliation to make — a command line has a
// verdict about the command and a verdict about the files it redirects into —
// and two copies of this ordering are two places for "hard outranks soft" to
// stop being true.
//
// Hard denials outrank soft ones because only the soft ones are demotable by a
// gate mode or clearable by a grant; a warn outranks an allow because it
// carries a note that must survive the merge.
func BlockStrength(d Decision) int {
	switch {
	case d.Blocked() && d.Severity == Hard:
		return 3
	case d.Blocked():
		return 2
	case d.Action == Warn:
		return 1
	default:
		return 0
	}
}

// Overridable reports whether a grant could clear this decision.
func (d Decision) Overridable() bool {
	return d.Action == Deny && d.Severity == Soft
}

// Clean reports whether the decision is an ordinary pass: allowed, not
// overridden, not demoted, with every check having run. This is the predicate
// evidence reporting uses, so a green run assembled from overrides and
// degraded checks cannot be summarised as if it were strict.
func (d Decision) Clean() bool {
	return d.Action == Allow && d.GrantID == "" && d.Demoted == "" &&
		d.Widened == "" && len(d.Degraded) == 0
}

func allow(reason, target, taskID string) Decision {
	return Decision{Action: Allow, Rule: RuleNone, Severity: None, Reason: reason, Target: target, TaskID: taskID}
}

func deny(rule RuleID, reason, target, taskID string) Decision {
	return Decision{Action: Deny, Rule: rule, Severity: SeverityOf(rule), Reason: reason, Target: target, TaskID: taskID}
}

func warn(rule RuleID, reason, target, taskID string) Decision {
	return Decision{Action: Warn, Rule: rule, Severity: SeverityOf(rule), Reason: reason, Target: target, TaskID: taskID}
}
