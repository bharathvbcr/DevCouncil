// Package flags defines DevCouncil's 12 gate, policy, and grants flag
// definitions and registers them against the neutral flagreg registry engine.
package flags

import (
	"fmt"
	"time"

	"github.com/bharathvbcr/flagreg"
)

// EnvPrefix is the environment variable prefix used by the devcouncil host
// when loading gate, policy, and grants settings.
const EnvPrefix = "MANVI_"

// LegacyEnvPrefix is the retired environment variable prefix that is refused
// on startup so operators are told to migrate to EnvPrefix.
const LegacyEnvPrefix = "DEVHARNESS_"

// EnvKey returns the environment variable name for key under EnvPrefix.
func EnvKey(key string) string {
	return flagreg.EnvKeyWithPrefix(EnvPrefix, key)
}

// Flag keys DevCouncil defines for gate, policy, and grants evaluation.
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

// Postures are the three ways the gate can be run.
const (
	PostureDev    = "dev"
	PostureStrict = "strict"
	PostureYolo   = "yolo"
)

// PostureEffect describes what a posture does to the gates, in the three
// lengths the surfaces need.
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

// DefineGateFlags registers DevCouncil's 12 gate, policy, and grants flag
// definitions on a neutral flagreg.Registry.
func DefineGateFlags(r *flagreg.Registry) error {
	// modes is written strictest first, so it is both the legal set and the
	// order a repository-scope config may only move a gate along.
	modes := []string{ModeEnforce, ModeAdvisory, ModeOff}
	defs := []flagreg.Def{
		{
			Key: HarnessPosture, Kind: flagreg.KindEnum, Values: []string{PostureDev, PostureStrict, PostureYolo},
			Ladder:  []string{PostureStrict, PostureDev, PostureYolo},
			Default: PostureDev, Safest: PostureStrict, Mutable: flagreg.HumanOnly, Safety: true,
			Description: "Development posture. dev: soft scope rules report instead of blocking, so the harness can be run while it is being built, while hard rules (credentials, outside-root, agent configs, git safety) still enforce. strict: everything enforces. yolo: every gate is off, hard rules included, and nothing is put to the operator for approval. A gate mode or policy.hard_rules.enabled set explicitly overrides this.",
		},
		{
			Key: PolicyFileMode, Kind: flagreg.KindEnum, Values: modes, Ladder: modes, Default: ModeEnforce,
			Mutable: flagreg.HumanOnly, Safety: true,
			Description: "File write gate: enforce blocks, advisory records findings, off skips soft rules. Hard rules always run. Left unset, harness.posture chooses.",
		},
		{
			Key: PolicyCommandMode, Kind: flagreg.KindEnum, Values: modes, Ladder: modes, Default: ModeEnforce,
			Mutable: flagreg.HumanOnly, Safety: true,
			Description: "Shell command gate. Same vocabulary as the file gate. Left unset, harness.posture chooses.",
		},
		{
			Key: PolicyHardRules, Kind: flagreg.KindBool, Default: "true",
			Mutable: flagreg.Startup, Safety: true,
			Description: "Hard rules (outside-root, secret paths, restricted paths, git safety). Startup-only and never agent-settable; turning this off is reported on every run, and every decision made without them is recorded as degraded. Left unset, the yolo posture turns them off; any other posture leaves them on.",
		},
		{
			Key: PolicyNeighborScope, Kind: flagreg.KindBool, Default: "true",
			Mutable:     flagreg.HumanOnly,
			Description: "Allow writes in the same or a neighbouring subsystem as a planned file, per the repo map.",
		},
		{
			Key: PolicyScopeSameDir, Kind: flagreg.KindBool, Default: "true",
			Mutable: flagreg.HumanOnly,
			Description: "When the repo map cannot place a path in a subsystem, allow writes in the same directory as a writable planned file. " +
				"The repository root never counts as such a directory, the allow is recorded as degraded, and this has no effect at all when " +
				"policy.scope.allow_neighbors is off — it is that rung's fallback, not a second one.",
		},
		{
			Key: GrantsEnabled, Kind: flagreg.KindBool, Default: "true",
			Mutable:     flagreg.HumanOnly,
			Description: "Master switch for the override seam. Off means a soft block can only be cleared by changing task scope.",
		},
		{
			// Ladder declared because the shipped default is the loose end: a
			// repository that turns agent self-grants off is tightening, and the
			// derived order (safest = default) would refuse it.
			Key: GrantsAgentEnabled, Kind: flagreg.KindBool, Default: "true", Ladder: []string{"false", "true"},
			Mutable: flagreg.HumanOnly, Safety: true,
			Description: "Allow agents to grant their own overrides for agent-grantable rules within their lease scope.",
		},
		{
			// Floored because a ceiling of zero or less admits no grant: Issue
			// would mint one already expired. Turning agent grants off is
			// grants.agent.enabled, not a zero lifetime.
			Key: GrantsAgentMaxTTL, Kind: flagreg.KindDuration, Default: "15m", MinDuration: time.Second,
			Mutable: flagreg.HumanOnly, Safety: true,
			Description: "Ceiling on the lifetime of an agent-issued grant.",
		},
		{
			Key: GrantsHumanMaxTTL, Kind: flagreg.KindDuration, Default: "8h", MinDuration: time.Second,
			Mutable:     flagreg.HumanOnly,
			Description: "Ceiling on the lifetime of a human-issued grant.",
		},
		{
			Key: GrantsRequireReason, Kind: flagreg.KindBool, Default: "true",
			Mutable: flagreg.HumanOnly, Safety: true,
			Description: "Require a non-empty reason on every grant, so the evidence report can say why a block was cleared.",
		},
		{
			Key: GrantsAgentCommands, Kind: flagreg.KindBool, Default: "false",
			Mutable: flagreg.HumanOnly, Safety: true,
			Description: "Let an agent clear its own command-allowlist blocks, matching DevCouncil's agent_appended_allowed_commands. Off by default: an unplanned file write is still bounded by the gates above and by the verifier, whereas an arbitrary command is the mechanism those gates run through. Git-safety rules stay closed either way.",
		},
	}
	if err := r.Define(defs...); err != nil {
		return fmt.Errorf("devcouncil gate flag catalogue: %w", err)
	}
	return nil
}

// NewGateRegistry returns a registry with DevCouncil's 12 gate, policy, and
// grants flags defined, the repository config file loaded (if configPath is
// non-empty), and the environment layer loaded using EnvPrefix with fail-closed
// validation against legacy and unknown environment variables.
func NewGateRegistry(configPath string, opts ...flagreg.Option) (*flagreg.Registry, error) {
	allOpts := make([]flagreg.Option, 0, len(opts)+5)
	allOpts = append(allOpts,
		flagreg.WithEnvPrefix(EnvPrefix),
		flagreg.WithLegacyEnvPrefix(LegacyEnvPrefix),
		flagreg.WithStrictEnv(),
		flagreg.WithAllowedEnv(IsRuntimeEnv),
		flagreg.WithDeferredNamespaces(deferredFlagNamespaces...),
	)
	allOpts = append(allOpts, opts...)
	r := flagreg.New(allOpts...)
	if err := DefineGateFlags(r); err != nil {
		return nil, err
	}
	if _, err := flagreg.LoadConfigFile(r, configPath); err != nil {
		return nil, err
	}
	if err := r.LoadEnv(); err != nil {
		return nil, err
	}
	return r, nil
}

// EffectiveGateMode resolves the mode a gate actually runs in.
//
// An explicitly set mode always wins; an operator who typed a value meant it.
// Only a mode still sitting on its default defers to the posture, and the
// returned origin names whichever setting actually decided, so an operator
// knows which one to change.
func EffectiveGateMode(r *flagreg.Registry, modeFlag string) (mode string, origin flagreg.Origin, err error) {
	value, err := r.Lookup(modeFlag)
	if err != nil {
		return "", "", err
	}
	if value.Origin != flagreg.OriginDefault {
		return value.Raw, value.Origin, nil
	}

	posture, postureOrigin, err := r.String(HarnessPosture)
	if err != nil {
		return "", "", err
	}
	// The default arm is enforce, and it covers strict together with any value
	// this code does not recognise. A posture it cannot map must resolve to the
	// strictest mode, never the loosest.
	switch posture {
	case PostureDev:
		return ModeAdvisory, postureOriginOf(PostureDev, postureOrigin), nil
	case PostureYolo:
		return ModeOff, postureOriginOf(PostureYolo, postureOrigin), nil
	default:
		return ModeEnforce, postureOrigin, nil
	}
}

func postureOriginOf(posture string, origin flagreg.Origin) flagreg.Origin {
	return flagreg.Origin(fmt.Sprintf("%s=%s/%s", HarnessPosture, posture, origin))
}

// EffectiveHardRules resolves whether the hard rules actually run.
//
// An explicitly set flag wins over the posture, in both directions: an operator
// who wrote policy.hard_rules.enabled=true meant it, and yolo does not overrule
// a value someone typed.
func EffectiveHardRules(r *flagreg.Registry) (on bool, origin flagreg.Origin, err error) {
	value, err := r.Lookup(PolicyHardRules)
	if err != nil {
		return false, "", err
	}
	if value.Origin != flagreg.OriginDefault {
		return r.Bool(PolicyHardRules)
	}

	posture, postureOrigin, err := r.String(HarnessPosture)
	if err != nil {
		return false, "", err
	}
	if posture == PostureYolo {
		return false, postureOriginOf(PostureYolo, postureOrigin), nil
	}
	return r.Bool(PolicyHardRules)
}
