// Package verify is the Phase-5 verifier: Report/Gap/NextAction shapes that
// match the Python MCP/CLI goldens, plus the gate orchestration that produces
// them. Pure diff∩scope / stub / secret / coverage work stays in dc-verify;
// this package owns task-shaped orchestration, command evidence, and
// persistence via dcstore.
package verify

import (
	"errors"
	"sort"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/dcverify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/devmap"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/lappi"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
)

// Gap is one verification finding. Field names and nullability match the
// Python domain.gap.Gap / MCP payload.
type Gap struct {
	ID                         string   `json:"id"`
	Severity                   string   `json:"severity"`
	GapType                    string   `json:"gap_type"`
	RequirementID              *string  `json:"requirement_id"`
	TaskID                     string   `json:"task_id"`
	Description                string   `json:"description"`
	Evidence                   []string `json:"evidence"`
	RecommendedFix             string   `json:"recommended_fix"`
	Blocking                   bool     `json:"blocking"`
	File                       *string  `json:"file"`
	Line                       *int     `json:"line"`
	SuggestedCommand           *string  `json:"suggested_command"`
	AcceptanceCriterionID      *string  `json:"acceptance_criterion_id"`
	StdoutPath                 *string  `json:"stdout_path"`
	StderrPath                 *string  `json:"stderr_path"`
	ExpectedVerificationMethod *string  `json:"expected_verification_method"`
}

// NextAction is the machine-routable repair contract derived from a Gap.
type NextAction struct {
	GapID                      string   `json:"gap_id"`
	GapType                    string   `json:"gap_type"`
	Category                   string   `json:"category"`
	Severity                   string   `json:"severity"`
	Blocking                   bool     `json:"blocking"`
	Action                     string   `json:"action"`
	File                       *string  `json:"file"`
	Line                       *int     `json:"line"`
	AcceptanceCriterionID      *string  `json:"acceptance_criterion_id"`
	ExpectedVerificationMethod *string  `json:"expected_verification_method"`
	MissingEvidence            *string  `json:"missing_evidence"`
	SuggestedCommand           *string  `json:"suggested_command"`
	Evidence                   []string `json:"evidence"`
	StdoutPath                 *string  `json:"stdout_path"`
	StderrPath                 *string  `json:"stderr_path"`
}

// Per-check execution statuses for deterministic verification check lists.
const (
	CheckStatusPassed        = "passed"
	CheckStatusFailed        = "failed"
	CheckStatusNotRun        = "not_run"
	CheckStatusNotApplicable = "not_applicable"
)

// CheckStatus reports the deterministic execution outcome of one verification
// check using fixed privacy-safe vocabulary codes (never raw stderr, symbol
// names, or unredacted paths).
type CheckStatus struct {
	Name   string `json:"name"`
	Status string `json:"status"`
	Reason string `json:"reason,omitempty"`
}

// SortCheckStatuses returns a deterministically sorted copy of checks ordered
// by check name (with status and reason as tiebreakers).
func SortCheckStatuses(in []CheckStatus) []CheckStatus {
	if len(in) == 0 {
		return []CheckStatus{}
	}
	out := append([]CheckStatus(nil), in...)
	sort.Slice(out, func(i, j int) bool {
		if out[i].Name != out[j].Name {
			return out[i].Name < out[j].Name
		}
		if out[i].Status != out[j].Status {
			return out[i].Status < out[j].Status
		}
		return out[i].Reason < out[j].Reason
	})
	return out
}

// MCPResult is the leased verify_task success payload (golden mcp/verify).
type MCPResult struct {
	OK                    bool     `json:"ok"`
	TaskID                string   `json:"task_id"`
	Passed                bool     `json:"passed"`
	Status                string   `json:"status"`
	GateMode              string   `json:"gate_mode"`
	GateModeOrigin        string   `json:"gate_mode_origin,omitempty"`
	GateModeError         string   `json:"gate_mode_error,omitempty"`
	Difficulty            string   `json:"difficulty"`
	DiffEmpty             bool     `json:"diff_empty"`
	CoverageMeasured      bool     `json:"coverage_measured"`
	CoverageSkippedReason string   `json:"coverage_skipped_reason,omitempty"`
	CompilerActive        bool     `json:"compiler_active"`
	VerificationMode      string   `json:"verification_mode"`
	VerificationSkipped   bool     `json:"verification_skipped"`
	Sandbox               string   `json:"sandbox"`
	RigorApplied          []string `json:"rigor_applied"`
	RigorSkippedReason    string   `json:"rigor_skipped_reason,omitempty"`
	// DegradedReasons names the checks that could not run or failed without
	// blocking when Status is "degraded". Degraded is never passed.
	DegradedReasons      []string                           `json:"degraded_reasons,omitempty"`
	Checks               []CheckStatus                      `json:"checks,omitempty"`
	Structural           *StructuralReport                  `json:"structural,omitempty"`
	CompletenessEnvelope *devmap.DevMapCompletenessEnvelope `json:"devmap_completeness,omitempty"`
	BlockingGaps         []Gap                              `json:"blocking_gaps"`
	NextActions          []NextAction                       `json:"next_actions"`
	AdvisoryActions      []NextAction                       `json:"advisory_actions"`
	AllowedNextTools     []string                           `json:"allowed_next_tools"`
}

// TaskCLIResult is one task entry inside the CLI verify --json envelope.
type TaskCLIResult struct {
	TaskID                string                             `json:"task_id"`
	Status                string                             `json:"status"`
	GateMode              string                             `json:"gate_mode"`
	GateModeOrigin        string                             `json:"gate_mode_origin,omitempty"`
	GateModeError         string                             `json:"gate_mode_error,omitempty"`
	Difficulty            string                             `json:"difficulty"`
	DiffEmpty             bool                               `json:"diff_empty"`
	CoverageMeasured      bool                               `json:"coverage_measured"`
	CoverageSkippedReason string                             `json:"coverage_skipped_reason,omitempty"`
	CompilerActive        bool                               `json:"compiler_active"`
	VerificationMode      string                             `json:"verification_mode"`
	VerificationSkipped   bool                               `json:"verification_skipped"`
	RigorApplied          []string                           `json:"rigor_applied"`
	RigorSkippedReason    string                             `json:"rigor_skipped_reason,omitempty"`
	DegradedReasons       []string                           `json:"degraded_reasons,omitempty"`
	Checks                []CheckStatus                      `json:"checks,omitempty"`
	Structural            *StructuralReport                  `json:"structural,omitempty"`
	CompletenessEnvelope  *devmap.DevMapCompletenessEnvelope `json:"devmap_completeness,omitempty"`
	GapCount              int                                `json:"gap_count"`
	BlockingGapCount      int                                `json:"blocking_gap_count"`
	Gaps                  []Gap                              `json:"gaps"`
	NextActions           []NextAction                       `json:"next_actions"`
	AdvisoryActions       []NextAction                       `json:"advisory_actions"`
	// NotRun is set only on an entry with status "not_run": a task a
	// multi-task run reached after judging others, which it could not judge.
	NotRun *NotRun `json:"not_run,omitempty"`
}

// CLIResult is the `dev verify --json` / `devcouncil verify --json` envelope.
type CLIResult struct {
	OK             bool   `json:"ok"`
	GateMode       string `json:"gate_mode"`
	GateModeOrigin string `json:"gate_mode_origin,omitempty"`
	GateModeError  string `json:"gate_mode_error,omitempty"`
	ProcessedTasks int    `json:"processed_tasks"`
	VerifiedTasks  int    `json:"verified_tasks"`
	BlockedTasks   int    `json:"blocked_tasks"`
	// DegradedTasks counts tasks whose gates did not all run: never verified.
	DegradedTasks                int             `json:"degraded_tasks,omitempty"`
	CompletedWithoutVerification int             `json:"completed_without_verification"`
	TotalGaps                    int             `json:"total_gaps"`
	Tasks                        []TaskCLIResult `json:"tasks"`
	Error                        string          `json:"error,omitempty"`
	// NotRun is set when the command ended without judging a task: the id is
	// not in this store, or the store could not be read. It is absent on every
	// run that judged something, and a not-run counts toward none of the
	// verdict totals above.
	NotRun *NotRun `json:"not_run,omitempty"`
}

// Reasons a verify can end without a verdict (NotRun.Reason).
const (
	NotRunTaskNotFound     = "task_not_found"
	NotRunStoreUnavailable = "store_unavailable"
	NotRunStoreError       = "store_error"
)

// NotRun says a verify did not run. It appears in two places and never beside
// a verdict for the same task: top-level on CLIResult when the run judged
// nothing (processed_tasks is 0), and on a tasks[] entry (status "not_run")
// when an earlier task in the same run was judged and a later one could not
// be. The totals never count it. It is not a verdict: "no such task here" is
// a different answer from "this task has blocking gaps", and a board card id is
// not a task in this store.
type NotRun struct {
	Reason string `json:"reason"`
	TaskID string `json:"task_id,omitempty"`
}

// ErrTaskNotFound matches (errors.Is) the error VerifyTask returns for an id
// this store does not hold. The error's text is unchanged — hosts surface it
// verbatim (the stop gate's SkipReason, MCP verify_error).
var ErrTaskNotFound = errors.New("task not found")

// ErrStoreUnavailable is VerifyTask's error for a nil store.
var ErrStoreUnavailable = errors.New("store unavailable")

type taskNotFoundError struct{ id string }

func (e taskNotFoundError) Error() string      { return "task " + e.id + " not found" }
func (taskNotFoundError) Is(target error) bool { return target == ErrTaskNotFound }

// storeReadError marks a failure to read the task from the store, keeping the
// underlying text as is.
type storeReadError struct{ err error }

func (e storeReadError) Error() string { return e.err.Error() }
func (e storeReadError) Unwrap() error { return e.err }

// notRunReason classifies an error from VerifyTask as a not-run reason; ok is
// false for an error that came from a run that was judging something.
func notRunReason(err error) (reason string, ok bool) {
	var read storeReadError
	switch {
	case errors.Is(err, ErrTaskNotFound):
		return NotRunTaskNotFound, true
	case errors.Is(err, ErrStoreUnavailable):
		return NotRunStoreUnavailable, true
	case errors.As(err, &read):
		return NotRunStoreError, true
	}
	return "", false
}

// GateState is a resolved gate mode with its provenance. It is what the entry
// points (VerifyTask, RunCLI, the stop gate) take in place of a bare mode, so
// that an invalid config reaches the payload instead of being flattened to a
// mode string on the way.
type GateState struct {
	Mode       string
	Origin     string
	ConfigPath string
	Error      string
}

// GateConfigInvalid is the gap type for a gate config that could not be read.
const GateConfigInvalid = dc.GateConfigInvalid

// VerifyEnvConfigInvalid is the gap type for an unreadable verify.env_allow.
const VerifyEnvConfigInvalid = dc.VerifyEnvConfigInvalid

// VerificationConfigInvalid is the gap type for an invalid verification.* or
// execution.* setting in .devcouncil/config.yaml.
const VerificationConfigInvalid = dc.VerificationConfigInvalid

// EvidenceBundle names one recorded evidence run and the independent facts it
// must match. The expected values come from whoever admitted the contract,
// never from the bundle itself; dcverify evidence-check compares the two.
type EvidenceBundle struct {
	ContractPath             string
	BundlePath               string
	ArtifactsRoot            string
	ExpectedContractSHA256   string
	ExpectedCapabilitySHA256 string
	ExpectedRunID            string
	ExpectedSessionID        string
	ExpectedEpoch            uint64
}

// VerifyOptions carries the opt-in parts of a verify. The zero value is the
// default run, the one VerifyTask and RunCLI make.
type VerifyOptions struct {
	// Evidence, when set, must prove each of the task's unit_test,
	// integration_test and static_check criteria in addition to the
	// verification commands discharging it. It never replaces the commands.
	Evidence *EvidenceBundle
}

// Input is everything orchestration needs from the outside world.
type Input struct {
	Root       string
	Task       *store.Task
	GateMode   string
	Difficulty string

	// GateOrigin, GateConfigPath and GateConfigError describe where GateMode
	// came from. An origin of "invalid" means the config could not be read as
	// a gate setting, GateMode is the enforce it fell back to, and Run adds a
	// blocking GateConfigInvalid gap naming the path and the error.
	GateOrigin      string
	GateConfigPath  string
	GateConfigError string

	// EnvPolicy is the environment the verification commands ran with; Run
	// records it in the evidence and reports an unreadable allowlist as a gap.
	EnvPolicy EnvPolicy

	// VerificationConfig holds the typed verification.* and execution.* policy
	// loaded from .devcouncil/config.yaml. When Err is non-empty, Run emits a
	// blocking hard-safety VerificationConfigInvalid gap.
	VerificationConfig VerificationConfig

	// ChangedFiles and DiffContent come from git (or a test double).
	// AddedFiles records newly added/untracked paths so DetectOrphanDiffGaps
	// distinguishes advisory new unit tests from modified files or bootstrap hooks.
	ChangedFiles []string
	AddedFiles   map[string]struct{}
	DiffContent  string
	DiffEmpty    bool
	WorkPresent  bool
	// MovedGitlinks are the submodule gitlinks the change touches. The diff
	// carries no bytes for the commits a moved one moved across, so Run names
	// each as not scanned in the degraded reasons.
	MovedGitlinks []proc.GitlinkChange
	// ToolStateDiff is the tool-owned state the secret gate reads, apart from
	// DiffContent: the other gates never see it. ToolStateUnscanned is what it
	// could not carry, each entry a degraded reason. See toolstate.go.
	ToolStateDiff        string
	ToolStateIndexDiff   string
	ToolStateBinaryPaths []string
	ToolStateUnscanned   []string

	// Commands are expected_tests, falling back to allowed_commands.
	Commands []string

	// Requirements are the requirements the task links to, which carry the
	// verification method of each acceptance criterion it claims.
	// RequirementsErr is set when they could not be read, and then every
	// claimed criterion blocks (criteria.go).
	Requirements    store.LinkedRequirements
	RequirementsErr error
	// Reviews is what verify read to judge the task's llm_review criteria.
	// Left zero by a caller whose task claims none; a claimed llm_review
	// criterion with zero evidence blocks, it is never discharged.
	Reviews ReviewEvidence

	// Evidence opts the run into per-criterion proof: Run has Rigor check the
	// bundle, and each unit_test, integration_test and static_check criterion
	// must pass on its own verdict in it as well as being discharged by the
	// verification commands. Nil, the default, leaves them to the commands.
	Evidence *EvidenceBundle
	// EvidenceReport and EvidenceErr are that check already made. When either
	// is set, Run uses it and does not call Rigor for one.
	EvidenceReport *dcverify.EvidenceCheckResponse
	EvidenceErr    error

	// StubWaivers and StubSigners authorize inline `allow-stub` findings in
	// enforce mode via out-of-band signed waivers (`.devcouncil/stub_waivers.json`
	// signed by a key in `.devcouncil/review_signers.json`). When left zero and
	// Root is set, Run loads them from Root.
	StubWaivers    dc.StubWaiverSet
	StubWaiversErr error
	StubSigners    dc.ReviewSigners
	StubSignersErr error

	// Rigor runs the stub, secret and diff∩coverage gates by spawning
	// dcverify. Nil means they do not run, which is reported as
	// RigorSkippedReason and never as a clean rigor pass.
	Rigor *dcverify.Client
	// CoveragePath is a coverage profile (Go coverprofile or LCOV) for the same
	// change. Empty means the coverage gate does not run; the findings gates
	// still do.
	CoveragePath string

	// GitErr is set when the git reads that produce ChangedFiles and
	// DiffContent failed. Run reports it as a blocking rigor_check_unavailable
	// gap: the gates below would otherwise judge an empty diff, which reads as
	// a clean one.
	GitErr error
	// AllowNoRigor is the explicit opt-out for enforce mode without dcverify.
	// Without it, a run whose secret and stub scans never ran is degraded, not
	// verified.
	AllowNoRigor bool

	// Lappi asks the Lappi agent about each changed file and records the
	// exchange, as DEVCOUNCIL_LAPPI_ASK / DEVCOUNCIL_LAPPI_COLLECT say. Nil
	// means neither. It can only add advisory, non-blocking gaps.
	Lappi *lappi.Asker

	// Sandbox names the resolved command execution sandbox ("local" by default,
	// or the host's read-only one, "bwrap-ro" or "seatbelt-ro", when requested
	// and validated by ParseSandbox).
	Sandbox string

	// OracleSnapshot is an optional pre-captured held-out oracle commitment
	// verified outside the agent sandbox after verification commands complete.
	// When OracleSnapshot is nil and OraclePaths is non-empty, Run captures a
	// snapshot before running verification commands and verifies it afterward.
	OracleSnapshot *OracleSnapshot
	OraclePaths    []string

	// DevMapCone carries optional symbol-impact cone evidence evaluated at
	// StrengthDerived (failing closed into DegradedReasons on incomplete walks).
	DevMapCone *DevMapConeEvidence

	// DevMapDiagnostics carries a pre-fetched diagnostics envelope (or test
	// fixture) evaluated by EvaluateStructuralDiagnostics.
	DevMapDiagnostics *devmap.Diagnostics
	// DevMapDiagnosticsErr records an error fetching DevMapDiagnostics so Run
	// fails closed into DegradedReasons instead of treating absence as clean.
	DevMapDiagnosticsErr error
	// DevMap is an optional DevMap client used to run multi-query structural
	// diagnostics (dead symbols, clusters, unwired files, clones, graph_intel)
	// scoped to changed or planned files. Nil skips the structural pass.
	DevMap StructuralClient
	// StructuralAdvisory forces structural diagnostic gaps to non-blocking
	// advisory findings even under enforce mode.
	StructuralAdvisory bool

	// RunCommand executes one verification command. Nil means commands are
	// skipped with reason "command runner unavailable".
	RunCommand func(command string) CommandOutcome
}

// WithGitState sets the inputs that come from one collection of the working
// tree: the change the gates judge, and whatever else the collection found.
// It is the one place the two are joined, so a caller that reads a GitState
// cannot forget part of it.
func (in *Input) WithGitState(state GitState) {
	in.ChangedFiles = state.Changed
	in.AddedFiles = state.Added
	in.DiffContent = state.Diff
	in.DiffEmpty = state.Empty
	in.WorkPresent = !state.Empty
	in.MovedGitlinks = state.MovedGitlinks
	in.ToolStateDiff = state.ToolStateDiff
	in.ToolStateIndexDiff = state.ToolStateIndexDiff
	in.ToolStateBinaryPaths = state.ToolStateBinaryPaths
	in.ToolStateUnscanned = state.ToolStateUnscanned
}

// CommandOutcome is the result of attempting to run one verification command.
type CommandOutcome struct {
	ExitCode int
	Summary  string
	Stdout   string
	Stderr   string
	TimedOut bool
	// Skipped is set when the runner refused to start the command (missing
	// tooling, not applicable). Never treat as pass.
	Skipped bool
	// SandboxUnavailable marks a Skipped outcome caused by an unavailable or
	// kernel-blocked OS read-only verification sandbox (`ORACLE-SANDBOX-UNAVAILABLE`),
	// which must emit a critical hard-safety `rigor_check_unavailable` gap.
	SandboxUnavailable bool
	Reason             string
	// OutputCaptured marks an outcome collected from a real process pipe
	// (runCommandWithPolicy), distinguishing an genuinely empty exit-0 test
	// stream (e.g. os._exit(0)) from a bare unit-test stub CommandOutcome{ExitCode: 0}.
	OutputCaptured bool
}

// strPtr helpers keep JSON nulls for unset optional fields.
func strPtr(s string) *string {
	if s == "" {
		return nil
	}
	return &s
}

func filePtr(s string) *string { return strPtr(s) }

func plannedExpectingChange(files []dc.PlannedFile) []string {
	out := make([]string, 0, len(files))
	for _, pf := range files {
		if pf.AllowedChange != dc.ChangeReadOnly {
			out = append(out, pf.Path)
		}
	}
	return out
}
