package flags

import (
	"fmt"
	"time"
)

// Flag keys DevCouncil defines for its policy gates and override grants.
// Referencing a flag by constant rather than by string literal means a rename
// is a compile error instead of a silent default.
const (
	// HarnessPosture is the top-level development posture. It is the one knob
	// an operator reaches for, and it governs the gate modes below unless one
	// of them is set explicitly.
	HarnessPosture = "harness.posture"

	// Policy gates.
	PolicyFileMode      = "policy.file.mode"
	PolicyCommandMode   = "policy.command.mode"
	PolicyHardRules     = "policy.hard_rules.enabled"
	PolicyNeighborScope = "policy.scope.allow_neighbors"
	PolicyScopeSameDir  = "policy.scope.allow_same_dir"

	// Override seam.
	GrantsEnabled       = "grants.enabled"
	GrantsAgentEnabled  = "grants.agent.enabled"
	GrantsAgentMaxTTL   = "grants.agent.max_ttl"
	GrantsHumanMaxTTL   = "grants.human.max_ttl"
	GrantsRequireReason = "grants.require_reason"
	GrantsAgentCommands = "grants.agent.allow_commands"
)

// Modes shared by the policy gates, mirroring DevCouncil's gates.mode vocabulary.
const (
	ModeEnforce  = "enforce"
	ModeAdvisory = "advisory"
	ModeOff      = "off"
)

// Postures are the three ways the gate harness can be run.
//
// PostureDev is the default, and that default is a deliberate decision about
// what this system is for right now. A harness under active development that
// hard-stops on every scope disagreement is a harness that gets switched off,
// and a gate nobody runs protects nothing. So in dev the *soft* rules — the
// ones that encode "this task did not plan that file" — record and report
// instead of blocking. Every one still appears in the run report, named, with
// the rule that fired; the operator sees exactly what a strict run would have
// stopped.
//
// What dev posture does not touch is the hard rules. Credentials, paths
// outside the repository, and the agent client configs stay closed, because
// those are not development friction — a write to .env is not a scope
// disagreement, and no posture makes it one. Turning those off is a separate,
// explicit, startup-only flag that marks every decision it touches.
//
// PostureYolo is dev taken to its end: the soft rules do not merely report,
// they stop being asked. It exists because the alternative operators actually
// reach for is worse — a session spent answering approval cards ends with the
// operator setting policy.hard_rules.enabled=false, or running the model
// outside the harness entirely, and neither leaves a record. yolo is the
// supported way to say "stop asking me", so that saying it is one legible,
// named setting rather than an improvised dismantling of the gate.
//
// yolo takes the hard rules down with the soft ones. That is the whole of the
// difference from dev, and it is a large difference: the credential-path,
// restricted-path, malformed-path, and outside-root rungs stop firing, and so
// do the git-safety rules that refuse a force push or an unsigned commit.
// The repository boundary goes with them — the write tools consult this same
// setting before resolving an escaping path, so under yolo the harness is not
// containing the agent to the repository at all. The only thing still refused
// is a path with no usable target: a NUL or control character, where the string
// the matcher sees and the string the kernel opens are not the same string.
//
// What does not change is the record. Every decision reached with the hard
// rules down carries policy.hard_rules.disabled in its Degraded list, so it
// can never be counted as a clean pass; the posture is never the safest value,
// so every run under it appears in Weakened(), in the run report, on the
// status bar, and in doctor; and it is human-only, because an agent that can
// put its own gate in yolo has no gate.
const (
	PostureDev    = "dev"
	PostureStrict = "strict"
	PostureYolo   = "yolo"
)

// PostureEffect describes what a posture does to the gates, in the three
// lengths the surfaces need.
//
// It is one function rather than a string literal per surface because the
// notice had already been copied into four of them, and a posture whose
// meaning is stated four times is a posture that will be described three
// different ways the first time it changes — which is exactly what adding a
// third posture does.
type PostureEffect struct {
	// Relaxed is true when this posture is not enforcing the soft rules.
	Relaxed bool
	// Short is a clause for a status bar, where there is no room for a
	// sentence: "dev posture demotes scope rules".
	Short string
	// Notice is the full sentence a session banner prints. It always says what
	// still blocks, because a warning that only lists what was turned off
	// reads as if everything was.
	Notice string
}

// DescribePosture returns what the named posture does. An unknown posture is
// reported as enforcing nothing away, because a posture this code does not
// recognise is not evidence that anything was relaxed.
func DescribePosture(posture string) PostureEffect {
	const stillBlocks = "Credential, outside-root, and agent-config rules still block."
	switch posture {
	case PostureDev:
		return PostureEffect{
			Relaxed: true,
			Short:   "dev posture demotes scope rules",
			Notice:  "dev posture: scope rules report instead of blocking. " + stillBlocks,
		}
	case PostureYolo:
		return PostureEffect{
			Relaxed: true,
			Short:   "yolo posture: all gates off, nothing contained",
			Notice: "yolo posture: every gate is off, hard rules included — credential paths, " +
				"restricted paths, git safety, and the repository boundary are not enforced, " +
				"and nothing is put to you for approval. Writes can land anywhere this process " +
				"can write. Every decision made this way is recorded as unchecked.",
		}
	default:
		return PostureEffect{}
	}
}

// DefineHarnessFlags registers the DevCouncil gate, policy, and grants
// catalogue and its runtime reach rules on a registry.
func DefineHarnessFlags(r *Registry) error {
	// modes is written strictest first, so it is both the legal set and the
	// order a repository-scope config may only move a gate along.
	modes := []string{ModeEnforce, ModeAdvisory, ModeOff}
	defs := []Def{
		{
			Key: HarnessPosture, Kind: KindEnum, Values: []string{PostureDev, PostureStrict, PostureYolo},
			Ladder:  []string{PostureStrict, PostureDev, PostureYolo},
			Default: PostureDev, Safest: PostureStrict, Mutable: HumanOnly, Safety: true,
			Description: "Development posture. dev: soft scope rules report instead of blocking, so the harness can be run while it is being built, while hard rules (credentials, outside-root, agent configs, git safety) still enforce. strict: everything enforces. yolo: every gate is off, hard rules included, and nothing is put to the operator for approval. A gate mode or policy.hard_rules.enabled set explicitly overrides this.",
		},
		{
			Key: PolicyFileMode, Kind: KindEnum, Values: modes, Ladder: modes, Default: ModeEnforce,
			Mutable: HumanOnly, Safety: true,
			Description: "File write gate: enforce blocks, advisory records findings, off skips soft rules. Hard rules always run. Left unset, harness.posture chooses.",
		},
		{
			Key: PolicyCommandMode, Kind: KindEnum, Values: modes, Ladder: modes, Default: ModeEnforce,
			Mutable: HumanOnly, Safety: true,
			Description: "Shell command gate. Same vocabulary as the file gate. Left unset, harness.posture chooses.",
		},
		{
			Key: PolicyHardRules, Kind: KindBool, Default: "true",
			Mutable: Startup, Safety: true,
			Description: "Hard rules (outside-root, secret paths, restricted paths, git safety). Startup-only and never agent-settable; turning this off is reported on every run, and every decision made without them is recorded as degraded. Left unset, the yolo posture turns them off; any other posture leaves them on.",
		},
		{
			Key: PolicyNeighborScope, Kind: KindBool, Default: "true",
			Mutable:     HumanOnly,
			Description: "Allow writes in the same or a neighbouring subsystem as a planned file, per the repo map.",
		},
		{
			Key: PolicyScopeSameDir, Kind: KindBool, Default: "true",
			Mutable: HumanOnly,
			Description: "When the repo map cannot place a path in a subsystem, allow writes in the same directory as a writable planned file. " +
				"The repository root never counts as such a directory, the allow is recorded as degraded, and this has no effect at all when " +
				"policy.scope.allow_neighbors is off — it is that rung's fallback, not a second one.",
		},

		{
			Key: GrantsEnabled, Kind: KindBool, Default: "true",
			Mutable:     HumanOnly,
			Description: "Master switch for the override seam. Off means a soft block can only be cleared by changing task scope.",
		},
		{
			// Ladder declared because the shipped default is the loose end: a
			// repository that turns agent self-grants off is tightening, and the
			// derived order (safest = default) would refuse it.
			Key: GrantsAgentEnabled, Kind: KindBool, Default: "true", Ladder: []string{"false", "true"},
			Mutable: HumanOnly, Safety: true,
			Description: "Allow agents to grant their own overrides for agent-grantable rules within their lease scope.",
		},
		{
			// Floored because a ceiling of zero or less admits no grant: Issue
			// would mint one already expired. Turning agent grants off is
			// grants.agent.enabled, not a zero lifetime.
			Key: GrantsAgentMaxTTL, Kind: KindDuration, Default: "15m", MinDuration: time.Second,
			Mutable: HumanOnly, Safety: true,
			Description: "Ceiling on the lifetime of an agent-issued grant.",
		},
		{
			Key: GrantsHumanMaxTTL, Kind: KindDuration, Default: "8h", MinDuration: time.Second,
			Mutable:     HumanOnly,
			Description: "Ceiling on the lifetime of a human-issued grant.",
		},
		{
			Key: GrantsRequireReason, Kind: KindBool, Default: "true",
			Mutable: HumanOnly, Safety: true,
			Description: "Require a non-empty reason on every grant, so the evidence report can say why a block was cleared.",
		},
		{
			Key: GrantsAgentCommands, Kind: KindBool, Default: "false",
			Mutable: HumanOnly, Safety: true,
			Description: "Let an agent clear its own command-allowlist blocks, matching DevCouncil's agent_appended_allowed_commands. Off by default: an unplanned file write is still bounded by the gates above and by the verifier, whereas an arbitrary command is the mechanism those gates run through. Git-safety rules stay closed either way.",
		},
	}
	if err := r.Define(defs...); err != nil {
		return fmt.Errorf("harness flag catalogue: %w", err)
	}
	// grants.* — gate.grantPolicyFrom copies these into the Ledger's Policy at
	// gate.New. Gate.ReloadPolicy recomputes it, which is why this is reload
	// rather than new-session.
	r.RegisterReachRules(ReachRule{Prefix: "grants.", Reach: ReachReload})
	return nil
}

// EffectiveGateMode resolves the mode a gate actually runs in.
//
// It lives here rather than in the gate because multiple callers need the same
// answer: the gate, when it settles a decision, and diagnostic commands when
// reporting what the gate will do. Those disagreeing is not a cosmetic bug —
// reporting "enforce" while the gate runs advisory actively misleads.
//
// An explicitly set mode always wins; an operator who typed a value meant it.
// Only a mode still sitting on its default defers to the posture, and the
// returned origin names whichever setting actually decided, so an operator
// knows which one to change.
func EffectiveGateMode(r *Registry, modeFlag string) (mode string, origin Origin, err error) {
	value, err := r.Lookup(modeFlag)
	if err != nil {
		return "", "", err
	}
	if value.Origin != OriginDefault {
		return value.Raw, value.Origin, nil
	}

	posture, postureOrigin, err := r.String(HarnessPosture)
	if err != nil {
		return "", "", err
	}
	// The default arm is enforce, and it covers strict together with any value
	// this code does not recognise. A posture it cannot map must resolve to the
	// strictest mode, never the loosest: an unrecognised setting is a reason to
	// enforce, not a licence to stop.
	switch posture {
	case PostureDev:
		return ModeAdvisory, postureOriginOf(PostureDev, postureOrigin), nil
	case PostureYolo:
		return ModeOff, postureOriginOf(PostureYolo, postureOrigin), nil
	default:
		return ModeEnforce, postureOrigin, nil
	}
}

// postureOriginOf names the posture that decided a mode, and where the posture
// itself came from, so an operator reading "off" knows which setting to change.
func postureOriginOf(posture string, origin Origin) Origin {
	return Origin(fmt.Sprintf("%s=%s/%s", HarnessPosture, posture, origin))
}

// EffectiveHardRules resolves whether the hard rules actually run, the way
// EffectiveGateMode resolves a gate mode and for the same reason: the gate and
// diagnostics must not be able to disagree about it.
//
// policy.hard_rules.enabled is startup-only, and the yolo posture reaches it
// without going through the registry — deliberately. Moving the flag itself
// would mean a runtime write to a sealed startup value, and the seal is the
// thing that stops a mid-turn caller from disarming the gate. Resolving it here
// instead leaves the flag exactly where an operator set it, and keeps the
// posture the single thing that has to be read to know what a run enforced.
//
// An explicitly set flag wins over the posture, in both directions: an operator
// who wrote policy.hard_rules.enabled=true meant it, and yolo does not overrule
// a value someone typed.
func EffectiveHardRules(r *Registry) (on bool, origin Origin, err error) {
	value, err := r.Lookup(PolicyHardRules)
	if err != nil {
		return false, "", err
	}
	if value.Origin != OriginDefault {
		return r.Bool(PolicyHardRules)
	}

	posture, postureOrigin, err := r.String(HarnessPosture)
	if err != nil {
		return false, "", err
	}
	if posture == PostureYolo {
		return false, postureOriginOf(PostureYolo, postureOrigin), nil
	}
	// Every other posture, including one this code cannot map, leaves the hard
	// rules where the flag put them. Failing to recognise a posture is not a
	// reason to stop enforcing the rules no posture was ever meant to reach.
	return r.Bool(PolicyHardRules)
}

// Retirement names a setting a catalogue used to define and no longer does,
// with the environment variable that used to set it and what to do instead.
type Retirement struct {
	Key string
	Env string
	Why string
}

// NewHarnessRegistry returns a registry with the DevCouncil gate, policy, and
// grants catalogue defined and the config and environment layers loaded.
//
// configPath is read at repository scope (LoadConfigFile): a Safety flag set
// there may only be tightened, and a line that would loosen one fails the build
// of the registry, naming the file, line and key. The environment is operator
// scope and keeps full authority.
// The environment is loaded here, before the caller holds the registry, so it
// is checked against this catalogue and the runtime names in runtimeenv.go
// only. A consumer that defines flags of its own on a custom-prefix registry
// should construct it with New(opts...), register its flags, retirements, and
// runtime variables, and call LoadEnv afterwards; a consumer using the default
// prefix may also register additional variables with DeclareRuntimeEnv before
// calling this.
func NewHarnessRegistry(configPath string, opts ...Option) (*Registry, error) {
	r := New(opts...)
	if err := DefineHarnessFlags(r); err != nil {
		return nil, err
	}
	if err := r.RefuseRetiredConfig(configPath); err != nil {
		return nil, err
	}
	if _, err := LoadConfigFile(r, configPath); err != nil {
		return nil, err
	}
	if err := r.LoadEnv(); err != nil {
		return nil, err
	}
	return r, nil
}

// Reach says how far a runtime change to a flag actually gets.
//
// A registry that accepts a change and reports the new value has done half a
// job: the other half is whether the code governed by that flag will read it.
// Most of a catalogue is consulted at the point of use, so a change lands
// immediately. A few keys are read once and snapshotted into something
// long-lived, and for those the honest answers are different — reload the thing
// that snapshotted it, or say plainly that it applies to the next session.
type Reach string

const (
	// ReachLive means every consumer reads the registry at the point of use, so
	// the next decision uses the new value.
	ReachLive Reach = "live"
	// ReachReload means a consumer snapshotted the value and an attended face
	// rebuilds that consumer when the flag moves. Live once the reload runs.
	ReachReload Reach = "reload"
	// ReachNewSession means the value is snapshotted into state a running
	// session cannot rebuild without dropping work in progress. Sessions
	// started afterwards pick it up; the ones already open do not.
	ReachNewSession Reach = "new-session"
	// ReachBoot is a startup-only flag: it cannot be moved after Seal at all.
	ReachBoot Reach = "boot"
)
