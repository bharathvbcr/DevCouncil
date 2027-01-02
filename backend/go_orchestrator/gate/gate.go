// Package gate composes the three seams a write must pass: the flag registry
// that says how strict the gate is, the policy ladder that decides, and the
// grant ledger that may clear a soft denial.
//
// It is the consumer in the seam rule — it owns none of the three definitions
// and is the only place that knows all three exist.
package gate

import (
	"fmt"
	"slices"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/flags"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/grants"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
)

// lineAllowance is the time judging one command line may take, its writes included.
var lineAllowance = policy.LineAllowance

// Gate decides whether a file operation may proceed.
type Gate struct {
	Flags  *flags.Registry
	Ledger *grants.Ledger
	Root   string
	// Subsystems may be nil; the policy layer reports that as a degradation.
	Subsystems policy.SubsystemMap
	// GlobalAllowedCommands supplement every task's own command allowlist.
	GlobalAllowedCommands []string
	// OrgPolicy is the active enterprise/organization-level policy snapshot
	// enforced across all write, command redirect, sibling worktree, and child
	// gate evaluations. Zero value means no enterprise restrictions.
	OrgPolicy policy.OrgPolicy
	// OrgPolicyLoader optionally loads the latest enterprise policy snapshot
	// when ReloadPolicy is called. If it returns an error, ReloadPolicy fails
	// closed and retains the previously active OrgPolicy.
	OrgPolicyLoader func() (policy.OrgPolicy, error)
	// Matcher answers every policy decision's pattern questions; nil is
	// fnmatch, which every host uses (docs/gusset-candidates.md). A matcher
	// that can fail turns its error into a hard denial under the engine
	// rules.
	Matcher policy.Matcher
	// OnIssue is notified after a grant is issued, so a composition root can
	// make it durable.
	//
	// The hook lives here because this is the one place every grant passes
	// through — the CLI's allow command, an agent's own request_override, and
	// an operator answering an approval card all land on RequestOverride. Left
	// to the callers, persistence is something each has to remember, and the
	// two that forgot issued grants that could never be reviewed afterwards,
	// which is the whole reason the ledger is written down.
	OnIssue func(grants.Grant)
	// OnChange is notified after every ledger mutation: issue, a single-use
	// grant consumed by a decision, and revoke. A host that persists the
	// ledger writes it down here; OnIssue alone left a spent single-use grant
	// and every revoke to evaporate on restart.
	OnChange func(grants.Change)

	// now is the clock a command line's allowance is read off. Nil is the real
	// one.
	now func() time.Time

	mu sync.Mutex
	// decided is a ring of the most recent maxRecordedDecisions decisions,
	// oldest at next once it has filled. A long-lived host asks the gate about
	// every write for the life of the process, so keeping them all grew without
	// end. tally holds the exact counts Report gives however many fell out of
	// the ring, and grantsUsed every grant any decision applied, which is what
	// IssuedSummary needs to be exact and is bounded by the ledger.
	decided    []policy.Decision
	next       int
	tally      tally
	grantsUsed map[string]bool

	// Hierarchy fields for child gates created via NewChild.
	// parent and label are immutable after NewChild returns.
	parent             *Gate
	label              string
	children           map[childKey]*childRecorder
	orgPolicyGen       uint64
	parentOrgPolicyGen uint64
}

// maxRecordedDecisions is how many decisions the gate keeps for Decisions and
// for the grant lines in Report. Older ones are counted, not kept.
const maxRecordedDecisions = 4096

// maxChildDecisions bounds per-child retained decisions so GrantLines and
// DenialLines in ChildReport stay bounded while counts remain exact.
const maxChildDecisions = 256

// childKey attributes child decisions by agent label and worktree root.
type childKey struct {
	label string
	root  string
}

// childRecorder aggregates decisions forwarded from one (label, root) child.
type childRecorder struct {
	decided []policy.Decision
	next    int
	tally   tally
}

func (c *childRecorder) record(decision policy.Decision) {
	if len(c.decided) < maxChildDecisions {
		c.decided = append(c.decided, decision)
	} else {
		c.decided[c.next] = decision
		c.next = (c.next + 1) % maxChildDecisions
	}
	c.tally.add(decision)
}

func (c *childRecorder) decisions() []policy.Decision {
	out := make([]policy.Decision, 0, len(c.decided))
	out = append(out, c.decided[c.next:]...)
	return append(out, c.decided[:c.next]...)
}

// tally is the exact per-outcome count of every decision the gate recorded.
type tally struct {
	total, clean, granted, demoted, widened, denied, degraded int
}

func (t *tally) add(decision policy.Decision) {
	t.total++
	switch {
	case decision.Blocked():
		t.denied++
	case decision.GrantID != "":
		t.granted++
	case decision.Demoted != "":
		t.demoted++
	case decision.Widened != "":
		t.widened++
	case decision.Clean():
		t.clean++
	}
	if len(decision.Degraded) > 0 {
		t.degraded++
	}
}

// New builds a gate from a flag registry.
func New(reg *flags.Registry, root string, subsystems policy.SubsystemMap) (*Gate, error) {
	p, err := grantPolicyFrom(reg)
	if err != nil {
		return nil, err
	}
	g := &Gate{
		Flags:      reg,
		Ledger:     grants.NewLedger(p),
		Root:       root,
		Subsystems: subsystems,
	}
	// The ledger is the one place every mutation passes through, so the gate's
	// hooks hang off its single change callback rather than off each caller.
	g.Ledger.SetOnChange(func(c grants.Change) {
		if c.Kind == grants.Issued && g.OnIssue != nil {
			g.OnIssue(c.Grant)
		}
		if g.OnChange != nil {
			g.OnChange(c)
		}
	})
	return g, nil
}

// NewChild creates a child gate rooted at wtRoot with the given agent label.
// The child shares the parent's Flags, Ledger, Subsystems, Matcher, and ledger
// callbacks (with its own copy of GlobalAllowedCommands and OrgPolicy snapshot)
// and forwards every recorded decision to the parent so parent.Report()
// aggregates all child decisions with per-child attribution and reflects them
// in Report.Strict().
func (g *Gate) NewChild(wtRoot, label string) *Gate {
	if g == nil {
		return nil
	}
	orgPolicy, orgGen := g.orgPolicySnapshot()
	g.mu.Lock()
	loader := g.OrgPolicyLoader
	g.mu.Unlock()
	return &Gate{
		Flags:                 g.Flags,
		Ledger:                g.Ledger,
		Root:                  wtRoot,
		Subsystems:            g.Subsystems,
		GlobalAllowedCommands: append([]string(nil), g.GlobalAllowedCommands...),
		OrgPolicy:             orgPolicy,
		OrgPolicyLoader:       loader,
		Matcher:               g.Matcher,
		OnIssue:               g.OnIssue,
		OnChange:              g.OnChange,
		parent:                g,
		label:                 label,
		parentOrgPolicyGen:    orgGen,
	}
}

// SetOrgPolicy atomically installs a defensive copy of p as this gate's active
// enterprise policy snapshot. Existing child gates created via NewChild observe
// the updated snapshot immediately on their next evaluation.
func (g *Gate) SetOrgPolicy(p policy.OrgPolicy) {
	g.mu.Lock()
	g.OrgPolicy = p.Clone()
	g.orgPolicyGen++
	g.mu.Unlock()
}

// ActiveOrgPolicy returns an immutable copy of the active enterprise policy
// snapshot for this gate.
func (g *Gate) ActiveOrgPolicy() policy.OrgPolicy {
	p, _ := g.orgPolicySnapshot()
	return p
}

func (g *Gate) orgPolicySnapshot() (policy.OrgPolicy, uint64) {
	g.mu.Lock()
	own := g.OrgPolicy.Clone()
	gen := g.orgPolicyGen
	parent := g.parent
	parentGen := g.parentOrgPolicyGen
	g.mu.Unlock()
	if parent != nil {
		pPolicy, pGen := parent.orgPolicySnapshot()
		if pGen != parentGen {
			return pPolicy, pGen
		}
	}
	return own, gen
}

func (g *Gate) fileGate(root string, allowNeighbors, allowSameDir, hardRules bool, orgPolicy policy.OrgPolicy, limit *policy.LineTime) policy.FileGate {
	return policy.FileGate{
		Root:                root,
		Subsystems:          g.Subsystems,
		AllowNeighbors:      allowNeighbors,
		AllowSameDir:        allowSameDir,
		HardRules:           hardRules,
		OrgForbiddenChanges: orgPolicy.Clone().ForbiddenChanges,
		Matcher:             g.Matcher,
		Time:                limit,
	}
}

// ReloadPolicy recomputes the grant policy from the registry and installs it,
// and refreshes OrgPolicy when OrgPolicyLoader is configured.
//
// Every other flag this gate consults is read at the point of use, so a change
// lands on the next decision without anyone doing anything. The six grants.*
// flags are the exception: they are copied into the ledger's policy when the
// gate is built, which was fine while nothing could move them after boot. Once
// a setting can be moved at runtime, that copy is a second answer to "are agent
// grants enabled" — and the registry, which is what the flag table reports, is
// not the one deciding.
//
// Callers run this after a successful move. The grants already in the ledger
// are kept; see Ledger.SetPolicy. If OrgPolicyLoader returns an error,
// ReloadPolicy fails closed and retains the previously active OrgPolicy and
// grant policy rather than dropping enterprise restrictions.
func (g *Gate) ReloadPolicy() error {
	p, err := grantPolicyFrom(g.Flags)
	if err != nil {
		return err
	}

	g.mu.Lock()
	loader := g.OrgPolicyLoader
	g.mu.Unlock()

	var loadedOrg policy.OrgPolicy
	var hasLoadedOrg bool
	if loader != nil {
		loadedOrg, err = loader()
		if err != nil {
			return err
		}
		hasLoadedOrg = true
	}

	if hasLoadedOrg {
		g.mu.Lock()
		g.OrgPolicy = loadedOrg.Clone()
		g.orgPolicyGen++
		g.mu.Unlock()
	}
	g.Ledger.SetPolicy(p)
	return nil
}

// EvaluateWrite runs the full decision path for one file operation.
//
// The order is deliberate. The policy ladder runs first and at full strength,
// so the record always shows what the rules actually said. Only then does a
// grant clear it, and only then does the gate mode demote it. A decision that
// was allowed because enforcement is off still carries the rule that would
// have fired — which is what makes an advisory run useful rather than blank.
func (g *Gate) EvaluateWrite(path string, task *dc.Task, op dc.Operation) (policy.Decision, error) {
	return g.evaluateWriteWithOrgPolicy(path, task, op, g.ActiveOrgPolicy(), nil)
}

func (g *Gate) evaluateWriteWithOrgPolicy(path string, task *dc.Task, op dc.Operation, orgPolicy policy.OrgPolicy, limit *policy.LineTime) (policy.Decision, error) {
	mode, modeOrigin, err := flags.EffectiveGateMode(g.Flags, flags.PolicyFileMode)
	if err != nil {
		return policy.Decision{}, err
	}
	hardRules, _, err := flags.EffectiveHardRules(g.Flags)
	if err != nil {
		return policy.Decision{}, err
	}
	neighbors, _, err := g.Flags.Bool(flags.PolicyNeighborScope)
	if err != nil {
		return policy.Decision{}, err
	}
	sameDir, _, err := g.Flags.Bool(flags.PolicyScopeSameDir)
	if err != nil {
		return policy.Decision{}, err
	}

	fg := g.fileGate(g.Root, neighbors, sameDir, hardRules, orgPolicy, limit)
	decision := fg.EvaluateFileChange(path, task, op, false)
	return g.settle(decision, mode, modeOrigin, flags.PolicyFileMode), nil
}

// EvaluateRead runs the decision path for reading one file.
//
// Composed like EvaluateWrite — ladder, then grant, then mode — so an operator
// meets one model rather than two. What it does not share is the scope half:
// see policy.FileGate.EvaluateRead for why reading is judged only against the
// credential paths.
func (g *Gate) EvaluateRead(path string, task *dc.Task) (policy.Decision, error) {
	mode, modeOrigin, err := flags.EffectiveGateMode(g.Flags, flags.PolicyFileMode)
	if err != nil {
		return policy.Decision{}, err
	}
	hardRules, _, err := flags.EffectiveHardRules(g.Flags)
	if err != nil {
		return policy.Decision{}, err
	}
	fg := g.fileGate(g.Root, false, false, hardRules, g.ActiveOrgPolicy(), nil)
	return g.settle(fg.EvaluateRead(path, task), mode, modeOrigin, flags.PolicyFileMode), nil
}

// EvaluateCommand runs the shell-command gate through the same three seams:
// the policy ladder decides, a grant may clear a soft denial, and the mode flag
// may demote one. Identical composition to EvaluateWrite, so an operator does
// not have to learn two models.
//
// Matching normalises away trailing redirections so allowlist entries stay
// single-clause, which means an approved command can still carry a redirect
// the ladder never looked at. Each target is therefore evaluated as the write
// it actually is, through exactly the path a WriteFile call faces — but only
// once the command's own decision has settled, because settling is where a
// grant and a mode demotion turn a denial into an allow. See
// EvaluateRedirectsOpsInRoot for the invariant and for what the earlier
// ordering let through.
func (g *Gate) EvaluateCommand(command string, task *dc.Task) (policy.Decision, error) {
	mode, modeOrigin, err := flags.EffectiveGateMode(g.Flags, flags.PolicyCommandMode)
	if err != nil {
		return policy.Decision{}, err
	}
	hardRules, _, err := flags.EffectiveHardRules(g.Flags)
	if err != nil {
		return policy.Decision{}, err
	}

	// One allowance for the command and for the files it writes, judged below.
	limit := policy.NewLineTime(g.now, lineAllowance)
	decision := policy.CommandGate{
		GlobalAllowedCommands: g.GlobalAllowedCommands,
		HardRules:             hardRules,
		Matcher:               g.Matcher,
		Time:                  limit,
		// Without the root, argv[0] normalisation cannot tell this tree's
		// .venv/bin/dev from a foreign one at the same layout, and fails
		// closed by normalising neither. Passing it restores the repo's own
		// venv CLI without restoring the launderer.
		Root: g.Root,
	}.EvaluateCommand(command, task)

	// settleCmd settles a command decision via the grant ledger and command
	// mode, recording it once. Attended escalation issues human grants keyed
	// to the exact raw command line shown to the operator rather than the
	// redirect-stripped normalized string, so if the normalized target has no
	// matching grant we also check the ledger against the raw command line.
	settleCmd := func(d policy.Decision) policy.Decision {
		if d.Blocked() {
			if cleared, used := g.Ledger.Apply(d); used {
				return g.record(cleared)
			}
			if command != "" && command != d.Target {
				raw := d
				raw.Target = command
				if cleared, used := g.Ledger.Apply(raw); used {
					return g.record(cleared)
				}
			}
		}
		return g.settle(d, mode, modeOrigin, flags.PolicyCommandMode)
	}

	// A hard denial for what the line does needs nothing further. It is
	// undemotable and ungrantable by construction, so the command cannot run and
	// its redirections cannot happen; analysing them would only replace a precise
	// refusal with a vaguer one.
	//
	// A hard denial for an unreadable construct is not that. It means the gate
	// could not read the line, and a host may treat that more gently than a
	// refusal for what the line does. Stopping here let `cd src && echo x > .env`
	// come back as a directory change, and a host that softened that would have
	// written .env having never shown it to the write gate. Those lines still
	// have their redirections judged, below.
	//
	// Every other outcome — allow, warn, and a *soft* denial — must have its
	// redirections judged too, and the soft denial is the case a `Blocked()` test
	// here gets wrong. A command the ladder soft-refuses would skip the rung
	// entirely; the posture then demotes that refusal, or a grant clears it, and
	// the write runs having never been shown to the write gate. That turns a
	// scope rule an operator chose to relax into a way past the credential rules
	// they did not: `exec > .env`, `false || echo x > .env` and `(echo x > .env)`
	// all wrote .env, while the same redirect alone was refused as path.secret.
	if decision.Blocked() && decision.Severity == policy.Hard && !policy.IsUnreadableRule(decision.Rule) {
		return settleCmd(decision), nil
	}

	orgPolicy := g.ActiveOrgPolicy()
	refusal, err := EvaluateRedirectsOpsInRootWithOptions(
		command, g.Root, taskIDOf(task),
		RedirectOptions{
			ScopeBound:     task != nil,
			OrgPolicyBound: orgPolicy.HasForbiddenChanges(),
			Time:           limit,
			Preview: func(target string, op dc.Operation) (policy.Decision, error) {
				return g.fileGate(g.Root, false, false, hardRules, orgPolicy, limit).EvaluateFileChange(target, task, op, false), nil
			},
		},
		func(target string, op dc.Operation) (policy.Decision, error) {
			// Through EvaluateWrite, not the bare ladder: a redirect target must be
			// judged by exactly what a direct write to the same path faces, ledger
			// and file-mode posture included, or the two surfaces contradict each
			// other. It also records the target decision, which is why the
			// FromTarget branch below does not record it again.
			return g.evaluateWriteWithOrgPolicy(target, task, op, orgPolicy, limit)
		},
		func(siblingRoot, target string, op dc.Operation) (policy.Decision, error) {
			// Registered sibling `git -C <sibling>` writes face hard rules against
			// the sibling worktree (never caller planned_files or RuleNoTask).
			fileMode, fileOrigin, err := flags.EffectiveGateMode(g.Flags, flags.PolicyFileMode)
			if err != nil {
				return policy.Decision{}, err
			}
			d := g.evaluateSiblingHardRules(siblingRoot, target, op, hardRules, orgPolicy, limit)
			if d.Blocked() && d.Severity == policy.Hard {
				return g.settle(d, fileMode, fileOrigin, flags.PolicyFileMode), nil
			}
			return d, nil
		},
	)
	if err != nil {
		return policy.Decision{}, err
	}
	if refusal.Refused && refusal.Unjudgeable && decision.Blocked() && decision.Severity == policy.Hard && !decision.AddedBySecondReading() {
		// The operand rung already named why it cannot judge this command
		// (command.operand.unverifiable), and keeps its rule and reason. It is
		// returned from here without the unreadable-only marker the fall-through
		// below adds, so a host that softens unreadable refusals cannot soften
		// this one: the unjudgeable word is refused outright.
		refusal.Decision.Rule = decision.Rule
		refusal.Decision.Reason = decision.Reason
	}
	if refusal.Refused {
		// Hard, unjudgeable, or rung-synthesised refusals win immediately
		// without settling the command decision, so a grant scoped to the
		// command is not consumed for a command that will not run — and so
		// hard file/sibling rules always override soft command denials.
		// Likewise, a soft target refusal that requires human authority
		// (!AgentCanGrant) outranks a soft command refusal that an agent may
		// self-grant (AgentCanGrant), so an agent-grantable command denial
		// never hides a stricter file rule.
		stricterFileAuthority := decision.Blocked() && decision.Severity != policy.Hard &&
			g.AgentCanGrant(decision.Rule) && !g.AgentCanGrant(refusal.Decision.Rule)
		if !refusal.FromTarget || refusal.Unjudgeable || refusal.Decision.Severity == policy.Hard || stricterFileAuthority {
			if refusal.FromTarget {
				return refusal.Decision, nil
			}
			// Synthesised by the rung itself, so nothing else has seen it. Recorded
			// here or the run summary undercounts a denial this gate made — a
			// fail-closed decision that Report() could not account for.
			return g.record(refusal.Decision), nil
		}
		// Soft target refusal (e.g. scope.operation, scope.unplanned): settle
		// the command decision first so a blocked command rule (such as
		// command.not_allowed) is surfaced before the soft file refusal. If
		// the command decision was allowed, granted, or demoted, return the
		// soft target refusal so a command grant or demotion never clears a
		// file-side refusal. settleCmd matches the grant ledger against both
		// the normalized clause and the raw command line.
		settled := settleCmd(decision)
		if settled.Blocked() {
			return settled, nil
		}
		return refusal.Decision, nil
	}
	// The redirects were judged and passed. A refusal that remains is only
	// "the gate could not read this", and the marker is what lets a host tell
	// that from "the gate forbids this". The ladder does not add it: it does
	// not judge redirects.
	// A line that names cmd or PowerShell anywhere is never vouched for (see
	// policy.WithUnreadableOnly); asked of the full line, since the decision's
	// target may be one clause of it.
	if decision.Blocked() && decision.Severity == policy.Hard && policy.IsUnreadableRule(decision.Rule) &&
		!policy.NamesCmdProgram(command) && !policy.NamesPowerShellProgram(command) {
		decision = policy.WithUnreadableOnly(decision)
	}
	return settleCmd(decision), nil
}

// EvaluateMCP runs the structured MCP policy gate through the same three seams
// as EvaluateCommand (policy ladder, grant ledger, and gate mode), evaluating
// operation kind, server name, tool name, and raw resource URI directly against
// allowlists without shell command-chain splitting or redirect parsing.
func (g *Gate) EvaluateMCP(req policy.MCPRequest, task *dc.Task) (policy.Decision, error) {
	mode, modeOrigin, err := flags.EffectiveGateMode(g.Flags, flags.PolicyCommandMode)
	if err != nil {
		return policy.Decision{}, err
	}
	hardRules, _, err := flags.EffectiveHardRules(g.Flags)
	if err != nil {
		return policy.Decision{}, err
	}

	decision := policy.CommandGate{
		GlobalAllowedCommands: g.GlobalAllowedCommands,
		HardRules:             hardRules,
		Matcher:               g.Matcher,
		Root:                  g.Root,
	}.EvaluateMCP(req, task)

	return g.settle(decision, mode, modeOrigin, flags.PolicyCommandMode), nil
}

// EvaluateCapability runs the unified capability policy engine for structured
// external capability operations (MCP tools, MCP resources, Open Plugins)
// without shell command-chain parsing.
//
// It composes the same three seams as EvaluateWrite and EvaluateCommand:
// policy ladder, grant ledger, and gate mode posture, recording every verdict
// in the run report.
func (g *Gate) EvaluateCapability(req policy.CapabilityRequest, task *dc.Task) (policy.Decision, error) {
	mode, modeOrigin, err := flags.EffectiveGateMode(g.Flags, flags.PolicyCommandMode)
	if err != nil {
		return policy.Decision{}, err
	}
	hardRules, _, err := flags.EffectiveHardRules(g.Flags)
	if err != nil {
		return policy.Decision{}, err
	}
	decision := policy.CapabilityGate{
		GlobalAllowedCapabilities: g.GlobalAllowedCommands,
		HardRules:                 hardRules,
		Matcher:                   g.Matcher,
	}.EvaluateCapability(req, task)
	return g.settle(decision, mode, modeOrigin, flags.PolicyCommandMode), nil
}

// OperationEvaluator judges one file a command would write — a redirection
// target or a file a command writes through its arguments — as the operation it
// actually is: dc.OpDelete for a file a command only removes (rm, rmdir,
// unlink, shred -u, git rm, git clean), dc.OpWrite for everything else.
//
// It is injected rather than fixed so the rung below has exactly one
// implementation across every plane that runs commands: the DevCouncil gate
// passes its own EvaluateWrite, flags and grant ledger and all, and the serve
// plane passes the host evaluation it already answers policy.check.file with.
// What must not vary — which components a command line has, what an
// unresolvable one means, and that a refused component refuses the command — is
// decided in one place.
type OperationEvaluator func(target string, op dc.Operation) (policy.Decision, error)

// SiblingOperationEvaluator judges one write performed against a registered
// sibling Git worktree (`git -C <sibling>`) in that sibling's canonical root.
type SiblingOperationEvaluator func(siblingRoot, target string, op dc.Operation) (policy.Decision, error)

func (g *Gate) evaluateSiblingHardRules(
	siblingRoot, target string,
	op dc.Operation,
	hardRules bool,
	orgPolicy policy.OrgPolicy,
	limit *policy.LineTime,
) policy.Decision {
	d := g.fileGate(siblingRoot, false, false, hardRules, orgPolicy, limit).EvaluateFileChange(target, nil, op, false)
	if d.Blocked() && d.Severity == policy.Hard {
		return d
	}
	return policy.Decision{
		Action: policy.Allow,
		Reason: "Sibling worktree write passed hard rules.",
		Target: target,
	}
}

// EvaluateSiblingHardRules judges one write performed against a registered
// sibling Git worktree (`git -C <sibling>`) using only hard rules in
// siblingRoot (never caller planned_files or RuleNoTask). Shared by
// Gate.EvaluateCommand and external command planes (such as Manvi's
// Server.checkCommand) so both enforce identical hard rules on sibling roots.
func EvaluateSiblingHardRules(
	siblingRoot, target string,
	op dc.Operation,
	hardRules bool,
	subsystems policy.SubsystemMap,
	matcher policy.Matcher,
) policy.Decision {
	return EvaluateSiblingHardRulesWithOrgPolicy(siblingRoot, target, op, hardRules, subsystems, matcher, policy.OrgPolicy{})
}

// EvaluateSiblingHardRulesWithOrgPolicy is EvaluateSiblingHardRules with
// enterprise OrgPolicy enforcement applied to the sibling worktree root.
func EvaluateSiblingHardRulesWithOrgPolicy(
	siblingRoot, target string,
	op dc.Operation,
	hardRules bool,
	subsystems policy.SubsystemMap,
	matcher policy.Matcher,
	orgPolicy policy.OrgPolicy,
) policy.Decision {
	d := policy.FileGate{
		Root:                siblingRoot,
		Subsystems:          subsystems,
		HardRules:           hardRules,
		OrgForbiddenChanges: orgPolicy.Clone().ForbiddenChanges,
		Matcher:             matcher,
	}.EvaluateFileChange(target, nil, op, false)
	if d.Blocked() && d.Severity == policy.Hard {
		return d
	}
	return policy.Decision{
		Action: policy.Allow,
		Reason: "Sibling worktree write passed hard rules.",
		Target: target,
	}
}

// RedirectRefusal is the redirect rung's outcome.
type RedirectRefusal struct {
	// Decision refuses the command. Meaningful only when Refused.
	Decision policy.Decision
	// Refused reports whether any component was refused.
	Refused bool
	// Unjudgeable marks the refusal for a word whose expansion the gate cannot
	// judge (policy.RedirectSet.Unjudgeable). A caller that already holds a hard
	// refusal for the same command keeps that rule (its operand rung got there
	// first), since both say the command is refused.
	Unjudgeable bool
	// FromTarget distinguishes the two kinds of refusal, and the distinction
	// is not cosmetic. True means the refusal is a target's own write decision:
	// the caller's WriteEvaluator produced it, so whatever that caller does
	// with decisions — record it, count it, log it — has already happened.
	// False means the rung synthesised the refusal itself and no evaluator ever
	// saw it, so a caller that keeps a run log must record it or summarise a
	// denial it never accounts for.
	FromTarget bool
}

// EvaluateRedirectsOpsInRoot is the harness's single redirect rung — the rung
// for every file a command line writes, with caller working tree attribution
// and per-operation semantics, routing writes performed via
// `git -C <registered sibling>` to evalSibling rather than evalWrite.
//
// INVARIANT: no command reaches execution with any component left unevaluated.
// A command line is not one subject but several — the command itself, and every
// file it would write: each output redirection's target, and each file a
// command writes through its arguments (sed -i, tee, cp, mv, rm; see
// policy.RedirectWritesInRoot). Allowlist matching deliberately normalises the
// redirections away so entries stay single-clause, so the string that matched
// is never the string that runs, and the targets are judged here or by nobody.
//
// A refusal is returned as-is, not folded back through the caller's command-mode
// demotion: a target that survived the file gate's own mode has been judged as
// the write it is, and demoting it a second time under a command flag would let
// the harness contradict how it treats a direct write to the same path.
//
// scopeBound reports whether the caller judges writes against a task's
// declared scope. Only then does a write the command line does not name — git
// apply, patch with no file operand, xargs or find running a writer — matter:
// the file gate cannot be asked about a path nobody can state, so the command
// is refused rather than run past a fence it cannot be checked against. With no
// scope bound there is no fence, and such a command is left to the rest of the
// ladder as before. The refusal reuses command.substitution, the rung's word
// for a write it cannot judge, so no new rule enters the contract.
// RedirectOptions configures policy bindings for
// EvaluateRedirectsOpsInRootWithOptions.
type RedirectOptions struct {
	// ScopeBound reports whether the caller judges writes against a task's
	// declared scope.
	ScopeBound bool
	// OrgPolicyBound reports whether an active enterprise policy defines
	// forbidden_changes rules that apply even when no task scope is declared.
	OrgPolicyBound bool
	// Time is the allowance the command line was judged under. Nil gives its
	// writes one of their own.
	Time *policy.LineTime
	// Preview answers as evalWrite does, and spends no grant and records nothing.
	// With it, a line that is refused softly for one file is not judged for another
	// that would not be refused hard, so that it uses up no grant for a line that
	// does not run.
	Preview OperationEvaluator
}

func EvaluateRedirectsOpsInRoot(command, root, taskID string, scopeBound bool, evalWrite OperationEvaluator, evalSibling SiblingOperationEvaluator) (RedirectRefusal, error) {
	return EvaluateRedirectsOpsInRootWithOptions(command, root, taskID, RedirectOptions{ScopeBound: scopeBound}, evalWrite, evalSibling)
}

// EvaluateRedirectsOpsInRootWithOptions is EvaluateRedirectsOpsInRoot with
// explicit task-scope and org-policy binding options.
func EvaluateRedirectsOpsInRootWithOptions(command, root, taskID string, opts RedirectOptions, evalWrite OperationEvaluator, evalSibling SiblingOperationEvaluator) (RedirectRefusal, error) {
	if opts.Time == nil {
		opts.Time = policy.NewLineTime(nil, lineAllowance)
	}
	set, err := policy.RedirectWritesInRoot(command, root)
	if err != nil {
		return RedirectRefusal{}, err
	}
	refusal, err := judgeRedirectSet(set, command, taskID, opts, evalWrite, evalSibling)
	if err != nil || forWhatItWrites(refusal) {
		return refusal, err
	}
	// The files only a shell parser sees written (policy.ParsedWrites) are judged by
	// themselves, so that they cannot change the answer for the others. They refuse
	// a line that was not, and otherwise count when the refusal is a hard one for a
	// file, or a hard one over a soft one.
	parsed := policy.ParsedWrites(command, root, set, opts.Time)
	if refusal.Refused && opts.Preview != nil {
		parsed.Targets = slices.DeleteFunc(parsed.Targets, func(target string) bool {
			op := dc.OpWrite
			if slices.Contains(parsed.Deletes, target) {
				op = dc.OpDelete
			}
			d, err := opts.Preview(target, op)
			return err == nil && !(d.Blocked() && d.Severity == policy.Hard)
		})
	}
	more, err := judgeRedirectSet(parsed, command, taskID, opts, evalWrite, evalSibling)
	if err != nil {
		if refusal.Refused {
			return refusal, nil
		}
		return RedirectRefusal{}, err
	}
	if !refusal.Refused || forWhatItWrites(more) || more.Refused && more.Decision.Severity == policy.Hard && refusal.Decision.Severity != policy.Hard {
		return more, nil
	}
	return refusal, nil
}

// forWhatItWrites reports whether a refusal is a hard one for a file the line
// writes, and not for what the gate could not read.
func forWhatItWrites(r RedirectRefusal) bool {
	return r.Refused && r.Decision.Severity == policy.Hard && !policy.IsUnreadableRule(r.Decision.Rule)
}

// judgeRedirectSet judges the writes of set, which command makes.
func judgeRedirectSet(set policy.RedirectSet, command, taskID string, opts RedirectOptions, evalWrite OperationEvaluator, evalSibling SiblingOperationEvaluator) (RedirectRefusal, error) {
	targets, opaque := set.Targets, set.Opaque
	// An opaque line is refused, but only after the files it does name are
	// judged: a refusal for a write the gate could not read must not hide the
	// one for a write it could (a credential target is path.secret, not this).
	opaqueReason := "A file this command writes — a redirection target or a file operand — is chosen " +
		"by a command substitution, or the line writes more files than the gate enumerates, " +
		"and was judged as an unverifiable write. Write to a literal file path or use your file editing tools instead."
	if set.OpaqueReason != "" {
		opaqueReason = set.OpaqueReason
	}
	opaqueRefusal := RedirectRefusal{
		Decision: policy.Decision{
			Action:   policy.Deny,
			Rule:     policy.RuleCommandSubstitution,
			Severity: policy.SeverityOf(policy.RuleCommandSubstitution),
			Reason:   opaqueReason,
			Target:   command,
			TaskID:   taskID,
		},
		Refused: true,
	}
	// A word whose expansion can steer its path is refused as hard as an
	// outside-root write: the gate cannot judge it, and resolving its text
	// lexically (an unset $zz that a ".." cancels) judges a different file than
	// the one the shell opens. No posture softens path.outside_root.
	unjudgeableRefusal := RedirectRefusal{}
	if len(set.Unjudgeable) > 0 {
		unjudgeableRefusal = RedirectRefusal{
			Decision: policy.Decision{
				Action:   policy.Deny,
				Rule:     policy.RuleOutsideRoot,
				Severity: policy.SeverityOf(policy.RuleOutsideRoot),
				Reason: fmt.Sprintf("Command writes a path (%s) whose expansion the gate cannot judge: it holds an "+
					"unset or computed variable, quoting or a brace that the shell expands next to \"..\", so the "+
					"file it opens may be outside the repository or a protected path. This is refused as unjudgeable, not "+
					"because the path is known to be outside. Spell the path out.", set.Unjudgeable[0]),
				Target: command,
				TaskID: taskID,
			},
			Refused:     true,
			Unjudgeable: true,
		}
	}
	var blocked []policy.Decision
	judgeSet := func(paths, delPaths []string, eval func(target string, op dc.Operation) (policy.Decision, error)) (bool, error) {
		deleted := make(map[string]bool, len(delPaths))
		for _, target := range delPaths {
			deleted[target] = true
		}
		for _, target := range paths {
			// A target that is an unjudgeable word, or is built from one (cp's
			// DIR/basename), is refused by unjudgeableRefusal and not judged by
			// its text: resolving that text lexically is the error, and a hard
			// verdict on the unexpanded spelling (path.malformed for the colon
			// in ${zz:-.}) would otherwise outrank the refusal that names what
			// is wrong. Redirection targets never reach here; argument writes
			// are kept in Targets for the operand rung and are skipped here.
			if builtFromUnjudgeable(target, set.Unjudgeable) {
				continue
			}
			if opts.Time.Up("the files the command writes") {
				return false, nil
			}
			op := dc.OpWrite
			if deleted[target] {
				op = dc.OpDelete
			}
			written, err := eval(target, op)
			if err != nil {
				return false, err
			}
			if !written.Blocked() {
				continue
			}
			written.Reason = fmt.Sprintf("Command writes a file the write gate refuses (%s): %s",
				target, written.Reason)
			stop := written.Severity == policy.Hard && !policy.IsUnreadableRule(written.Rule)
			blocked = append(blocked, written)
			if stop {
				return true, nil
			}
		}
		return false, nil
	}
	stopped, err := judgeSet(targets, set.Deletes, evalWrite)
	if err != nil {
		return RedirectRefusal{}, err
	}
	// The first sibling whose command writes files its text does not name.
	var siblingUnjudged *policy.SiblingWrite
	if !stopped && len(set.SiblingWrites) > 0 {
		if evalSibling == nil {
			return RedirectRefusal{
				Decision: policy.Decision{
					Action:   policy.Deny,
					Rule:     policy.RuleCommandSubstitution,
					Severity: policy.SeverityOf(policy.RuleCommandSubstitution),
					Reason: fmt.Sprintf("This command writes to registered sibling worktree %s, "+
						"but no sibling evaluator was provided to judge it.", set.SiblingWrites[0].Root),
					Target: command,
					TaskID: taskID,
				},
				Refused: true,
			}, nil
		}
		for _, sib := range set.SiblingWrites {
			sibRoot := sib.Root
			stopped, err = judgeSet(sib.Targets, sib.Deletes, func(target string, op dc.Operation) (policy.Decision, error) {
				return evalSibling(sibRoot, target, op)
			})
			if err != nil {
				return RedirectRefusal{}, err
			}
			if stopped {
				break
			}
			if sib.Unjudged != "" && siblingUnjudged == nil {
				unjudged := sib
				siblingUnjudged = &unjudged
			}
		}
	}
	chosen, refused := policy.MostImportant(blocked)
	if late, isLate := opts.Time.TimeRefusal(chosen); isLate && !unjudgeableRefusal.Refused {
		late.Target, late.TaskID = command, taskID
		return RedirectRefusal{Decision: late, Refused: true}, nil
	}
	// A hard refusal for a file comes first and a soft one last: a posture may let that
	// pass, and an agent may lift it, so it must not hide one for what is not known.
	forFile := RedirectRefusal{Decision: chosen, Refused: true, FromTarget: true}
	if refused && chosen.Severity == policy.Hard && !policy.IsUnreadableRule(chosen.Rule) {
		return forFile, nil
	}
	if unjudgeableRefusal.Refused {
		return unjudgeableRefusal, nil
	}
	// A sibling's files are another session's, never the caller's scope, so this
	// does not depend on scopeBound. Policy records why it could not name them
	// (git apply reads its targets from the patch); without this refusal that
	// reason was collected and never read, and the command ran unexamined.
	if siblingUnjudged != nil {
		return RedirectRefusal{
			Decision: policy.Decision{
				Action:   policy.Deny,
				Rule:     policy.RuleCommandSubstitution,
				Severity: policy.SeverityOf(policy.RuleCommandSubstitution),
				Reason: "This command writes files in the registered worktree " + siblingUnjudged.Root +
					" that its text does not name (" + siblingUnjudged.Unjudged + "), so they cannot be checked before it runs, " +
					"and that worktree belongs to another session. Apply changes to explicit file paths or use your file editing tools instead.",
				Target: command,
				TaskID: taskID,
			},
			Refused: true,
		}, nil
	}
	if (opts.ScopeBound || opts.OrgPolicyBound) && set.Unjudged != "" {
		reason := "This task has a declared scope, and this command writes files its text does not name (" +
			set.Unjudged + "), so they cannot be checked against the scope before it runs. " +
			"Apply changes to explicit file paths or use your file editing tools instead."
		if opts.OrgPolicyBound && !opts.ScopeBound {
			reason = "An active enterprise policy defines forbidden_changes rules, and this command writes files its text does not name (" +
				set.Unjudged + "), so they cannot be checked against the enterprise policy before it runs. " +
				"Apply changes to explicit file paths or use your file editing tools instead."
		} else if opts.OrgPolicyBound && opts.ScopeBound {
			reason = "This task has a declared scope and an active enterprise policy defines forbidden_changes rules, and this command writes files its text does not name (" +
				set.Unjudged + "), so they cannot be checked before it runs. " +
				"Apply changes to explicit file paths or use your file editing tools instead."
		}
		return RedirectRefusal{
			Decision: policy.Decision{
				Action:   policy.Deny,
				Rule:     policy.RuleCommandSubstitution,
				Severity: policy.SeverityOf(policy.RuleCommandSubstitution),
				Reason:   reason,
				Target:   command,
				TaskID:   taskID,
			},
			Refused: true,
		}, nil
	}
	if opaque {
		return opaqueRefusal, nil
	}
	if refused {
		return forFile, nil
	}
	return RedirectRefusal{}, nil
}

// builtFromUnjudgeable reports whether target is one of the unjudgeable words
// or is built from one (the DIR/basename of cp, the backup name of sed -i), by
// the same rule policy uses to tie an unjudgeable word to the targets it names.
func builtFromUnjudgeable(target string, unjudgeable []string) bool {
	for _, word := range unjudgeable {
		dir := strings.TrimRight(word, "/") + "/"
		if target == word || strings.HasPrefix(target, word) || strings.HasPrefix(target, dir) {
			return true
		}
	}
	return false
}

func taskIDOf(task *dc.Task) string {
	if task == nil {
		return ""
	}
	return task.ID
}

// settle applies the override ledger and then the gate mode, and records the
// decision. Shared by both gates so the two cannot drift apart.
func (g *Gate) settle(decision policy.Decision, mode string, modeOrigin flags.Origin, modeFlag string) policy.Decision {
	if decision.Blocked() {
		if cleared, used := g.Ledger.Apply(decision); used {
			decision = cleared
		}
	}

	// Mode demotion never touches a hard denial. A gate mode is an operator
	// saying they do not want scope enforcement, and that is a different
	// statement from wanting the credential and git-safety rules gone. Turning
	// those off is its own decision — policy.hard_rules.enabled, or the yolo
	// posture that resolves it — and it takes effect by stopping those rungs
	// from firing at all, not by demoting what they decided. A hard denial that
	// reached this point still stands.
	if decision.Blocked() && decision.Severity != policy.Hard {
		switch mode {
		case flags.ModeAdvisory, flags.ModeOff:
			decision.Action = policy.Allow
			decision.Demoted = fmt.Sprintf("%s=%s (%s)", modeFlag, mode, modeOrigin)
		}
	}

	return g.record(decision)
}

// record appends a decision to the run log without touching it.
//
// settle is the path for a decision the ledger and the gate mode still have a
// say over. This one is for a decision that has already been resolved by the
// rung that produced it and that neither seam may move again — the redirect
// rung's own refusal, which no evaluator recorded because no evaluator made it.
// Split out so there is a single place appending to g.decided: a second one is
// how a denial comes to be made and never counted.
func (g *Gate) record(decision policy.Decision) policy.Decision {
	g.mu.Lock()
	g.recordLocked(decision)
	parent := g.parent
	label := g.label
	root := g.Root
	g.mu.Unlock()
	if parent != nil {
		parent.recordChild(label, root, decision)
	}
	return decision
}

func (g *Gate) recordLocked(decision policy.Decision) {
	if len(g.decided) < maxRecordedDecisions {
		g.decided = append(g.decided, decision)
	} else {
		g.decided[g.next] = decision
		g.next = (g.next + 1) % maxRecordedDecisions
	}
	g.tally.add(decision)
	if decision.GrantID != "" {
		if g.grantsUsed == nil {
			g.grantsUsed = map[string]bool{}
		}
		g.grantsUsed[decision.GrantID] = true
	}
}

// recordChild folds a child gate's decision into this gate's aggregate counts,
// decision ring, and per-child attributed recorder, then propagates upward if
// this gate itself has a parent.
func (g *Gate) recordChild(label, root string, decision policy.Decision) {
	g.mu.Lock()
	g.recordLocked(decision)
	if g.children == nil {
		g.children = map[childKey]*childRecorder{}
	}
	key := childKey{label: label, root: root}
	cr := g.children[key]
	if cr == nil {
		cr = &childRecorder{}
		g.children[key] = cr
	}
	cr.record(decision)
	parent := g.parent
	g.mu.Unlock()
	if parent != nil {
		parent.recordChild(label, root, decision)
	}
}

// RequestOverride issues a grant that would clear a decision, on the given
// authority. It is the single entry point for both surfaces: a human answering
// a prompt and an agent calling a tool reach the same code and the same limits.
func (g *Gate) RequestOverride(d policy.Decision, by grants.Grantor, reason string, agentTask string) (grants.Grant, error) {
	req, err := grants.SuggestRequest(d, by)
	if err != nil {
		return grants.Grant{}, err
	}
	req.Reason = reason
	if by.Authority == grants.Agent {
		req.AgentTask = agentTask
	}
	grant, err := g.Ledger.Issue(req)
	if err != nil {
		return grant, err
	}
	return grant, nil
}

// AgentCanGrant reports whether an agent may clear this rule for itself, under
// the policy this gate was composed with. The recovery advice handed to an
// agent is built from this, so advice and ledger cannot disagree.
func (g *Gate) AgentCanGrant(rule policy.RuleID) bool {
	return g.Ledger.AgentMayGrant(rule)
}

// Decisions returns the most recent decisions this gate made, oldest first: all
// of them until there have been more than maxRecordedDecisions, then the last
// maxRecordedDecisions. Report's DecisionsDropped says how many fell out.
func (g *Gate) Decisions() []policy.Decision {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.decisionsLocked()
}

func (g *Gate) decisionsLocked() []policy.Decision {
	out := make([]policy.Decision, 0, len(g.decided))
	out = append(out, g.decided[g.next:]...)
	return append(out, g.decided[:g.next]...)
}

// Report is the run summary that keeps a green result honest: how many writes
// passed cleanly, how many were cleared by grant, how many were let through by
// a demoted gate, and which safety flags were moved off their defaults.
type Report struct {
	// Posture is the development posture the run executed under. It is
	// reported unconditionally because a clean result means something
	// different in each: under dev, the soft rules did not block, so "nothing
	// was denied" is not evidence that nothing would have been.
	Posture string `json:"posture"`
	// HardRules is whether the credential, restricted-path, outside-root, and
	// git-safety rungs actually ran. It is reported even when no decision was
	// made, because "nothing was denied" means something different when the
	// rules that deny were not asked.
	HardRules bool `json:"hard_rules"`
	Total     int  `json:"total"`
	Clean     int  `json:"clean"`
	Granted   int  `json:"granted"`
	Demoted   int  `json:"demoted"`
	Denied    int  `json:"denied"`
	// Widened counts writes authorised by scope an executor appended to its own
	// task. They are reported apart from Granted because the grant that first
	// argued for them expires and this does not: in a later run the appended
	// scope is still there with no grant beside it, and without this counter
	// that run would summarise as though the plan had authorised every write.
	Widened  int `json:"widened"`
	Degraded int `json:"degraded"`
	// The counts above cover every decision. GrantLines is drawn from the
	// decisions the gate still holds, a capped sample of the most recent
	// ones: DecisionsSampled of them, with DecisionsDropped older ones
	// counted but no longer held. A non-zero DecisionsDropped means a grant
	// applied only by a dropped decision is missing from GrantLines.
	DecisionsSampled int      `json:"decisions_sampled"`
	DecisionsDropped int      `json:"decisions_dropped"`
	GrantLines       []string `json:"grants,omitempty"`
	// IssuedGrantLines are grants that were issued and never applied. On an
	// unplanned path the grant's real effect is the scope it caused to be
	// written, so this is where the reason for a widening is recorded.
	IssuedGrantLines []string `json:"issued_grants,omitempty"`
	WeakenedFlags    []string `json:"weakened_flags,omitempty"`
	// Children breaks down policy decisions forwarded from child gates created
	// via Gate.NewChild, attributed by agent label and worktree root. Their
	// counts are already included in the top-level totals above so Strict()
	// remains a single conservative predicate for the whole run.
	Children []ChildReport `json:"children,omitempty"`
}

// ChildReport summarises the policy decisions forwarded by one child gate
// (created via Gate.NewChild), attributed to its agent label and worktree root.
type ChildReport struct {
	Label       string   `json:"label"`
	Root        string   `json:"root"`
	Total       int      `json:"total"`
	Clean       int      `json:"clean"`
	Granted     int      `json:"granted"`
	Demoted     int      `json:"demoted"`
	Denied      int      `json:"denied"`
	Widened     int      `json:"widened"`
	Degraded    int      `json:"degraded"`
	GrantLines  []string `json:"grants,omitempty"`
	DenialLines []string `json:"denials,omitempty"`
}

// Strict reports whether the run both enforced the rules and passed them.
//
// The posture is part of the predicate on purpose. A dev-posture run with no
// violations did not demote anything, so by the narrower reading it "passed on
// the rules alone" — but the soft rules were not enforcing, and a summary that
// cannot tell those two runs apart is the failure this whole layer exists to
// avoid. Strict is the honest, conservative answer to "was this checked?".
func (r Report) Strict() bool {
	// Denied is part of the predicate, and its absence was a defect rather than
	// a subtlety: a run whose only decision was a hard refusal to write .env
	// reported Strict() == true. "Was this checked?" and "did it pass?" are
	// both halves of what this answers, and a refusal is a failure of the
	// second one however cleanly the rules were enforced.
	return r.Posture == flags.PostureStrict && r.HardRules &&
		r.Denied == 0 && r.Granted == 0 && r.Demoted == 0 && r.Widened == 0 &&
		r.Degraded == 0 && len(r.WeakenedFlags) == 0
}

// Report summarises the run.
func (g *Gate) Report() Report {
	g.mu.Lock()
	decisions := g.decisionsLocked()
	t := g.tally
	used := make(map[string]bool, len(g.grantsUsed))
	for id := range g.grantsUsed {
		used[id] = true
	}
	type childSnap struct {
		key       childKey
		t         tally
		decisions []policy.Decision
	}
	var snaps []childSnap
	if len(g.children) > 0 {
		snaps = make([]childSnap, 0, len(g.children))
		for k, cr := range g.children {
			snaps = append(snaps, childSnap{
				key:       k,
				t:         cr.tally,
				decisions: cr.decisions(),
			})
		}
	}
	g.mu.Unlock()

	rep := Report{
		Total: t.total, Clean: t.clean, Granted: t.granted, Demoted: t.demoted,
		Widened: t.widened, Denied: t.denied, Degraded: t.degraded,
		DecisionsSampled: len(decisions),
		DecisionsDropped: t.total - len(decisions),
	}
	if posture, _, err := g.Flags.String(flags.HarnessPosture); err == nil {
		rep.Posture = posture
	}
	if hard, _, err := flags.EffectiveHardRules(g.Flags); err == nil {
		rep.HardRules = hard
	}
	rep.GrantLines = grants.Summary(decisions)
	rep.IssuedGrantLines = grants.IssuedSummary(g.Ledger.Issued(), used)
	for _, v := range g.Flags.Weakened() {
		rep.WeakenedFlags = append(rep.WeakenedFlags, fmt.Sprintf("%s=%s (%s)", v.Key, v.Raw, v.Origin))
	}
	if len(snaps) > 0 {
		sort.Slice(snaps, func(i, j int) bool {
			if snaps[i].key.label != snaps[j].key.label {
				return snaps[i].key.label < snaps[j].key.label
			}
			return snaps[i].key.root < snaps[j].key.root
		})
		rep.Children = make([]ChildReport, 0, len(snaps))
		for _, s := range snaps {
			var denials []string
			for _, d := range s.decisions {
				if d.Blocked() {
					denials = append(denials, fmt.Sprintf("%s on %s (%s)", d.Rule, d.Target, d.Severity))
				}
			}
			sort.Strings(denials)
			rep.Children = append(rep.Children, ChildReport{
				Label:       s.key.label,
				Root:        s.key.root,
				Total:       s.t.total,
				Clean:       s.t.clean,
				Granted:     s.t.granted,
				Demoted:     s.t.demoted,
				Denied:      s.t.denied,
				Widened:     s.t.widened,
				Degraded:    s.t.degraded,
				GrantLines:  grants.Summary(s.decisions),
				DenialLines: denials,
			})
		}
	}
	return rep
}

func grantPolicyFrom(reg *flags.Registry) (grants.Policy, error) {
	p := grants.DefaultPolicy()
	var err error
	if p.Enabled, _, err = reg.Bool(flags.GrantsEnabled); err != nil {
		return p, err
	}
	if p.AgentEnabled, _, err = reg.Bool(flags.GrantsAgentEnabled); err != nil {
		return p, err
	}
	if p.RequireReason, _, err = reg.Bool(flags.GrantsRequireReason); err != nil {
		return p, err
	}
	if p.AgentMaxTTL, _, err = reg.Duration(flags.GrantsAgentMaxTTL); err != nil {
		return p, err
	}
	if p.HumanMaxTTL, _, err = reg.Duration(flags.GrantsHumanMaxTTL); err != nil {
		return p, err
	}

	allowCommands, _, err := reg.Bool(flags.GrantsAgentCommands)
	if err != nil {
		return p, err
	}
	if allowCommands {
		p.AgentGrantableExtra = map[policy.RuleID]bool{
			policy.RuleCommandNotAllowed:    true,
			policy.RuleCapabilityNotAllowed: true,
		}
	}
	return p, nil
}
