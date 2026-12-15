// Package stopgate is the host-facing verify entry. MCP (and any other host)
// calls Run; Evaluate is the decision-only half. The heavy work is delegated
// to package verify. A check that could not run is never a pass — skip reasons
// stay on the decision and never invent MCPResult.Passed.
package stopgate

import (
	"context"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

// Result mirrors the Python StopGateResult fields consumers branch on.
type Result struct {
	OK               bool     `json:"ok"`
	Allow            bool     `json:"allow"`
	StopDecision     string   `json:"stop_decision,omitempty"`
	Reason           string   `json:"reason"`
	TaskID           string   `json:"task_id,omitempty"`
	Status           string   `json:"status,omitempty"`
	BlockingGapCount int      `json:"blocking_gap_count"`
	Skipped          bool     `json:"skipped"`
	SkipReason       string   `json:"skip_reason,omitempty"`
	VerifiedAt       string   `json:"verified_at,omitempty"`
	NextActions      []string `json:"next_actions,omitempty"`
}

// Input is what a host hook supplies.
type Input struct {
	Root     string
	Store    *store.Client
	TaskID   string
	GateMode string
	// GateOrigin, GateConfigPath and GateConfigError say where GateMode came
	// from; see verify.GateState. Empty when the caller pinned the mode.
	GateOrigin      string
	GateConfigPath  string
	GateConfigError string
	// Sandbox is the isolation requested; empty means local. Anything
	// verify.ParseSandbox refuses produces a skipped decision.
	Sandbox string
	// CoveragePath is an optional coverage profile for the diff∩coverage gate.
	// Empty means that gate does not run and the report says so. The MCP tool
	// leaves it empty: its input schema carries no field for a path.
	CoveragePath string
	// SkipVerify forces a skipped result (e.g. gate mode off, no lease).
	SkipVerify bool
	SkipReason string
}

// Outcome is the host payload: the stop decision plus the MCP verify body
// when a check actually ran. A skipped decision leaves MCP at its zero value
// (Passed=false) so a host cannot treat "could not run" as a pass.
type Outcome struct {
	Decision Result
	MCP      verify.MCPResult
	Gaps     []verify.Gap
}

// Evaluate runs verification (unless skipped) and maps it to a stop decision.
//
// Invariant: SkipVerify / store-unavailable / verify error / skipped gate mode
// (gates.mode: off) → Allow=false with Skipped=true, StopDecision="CONTINUE",
// and an explicit reason. Never Allow=true because a check did not run.
//
// Breaking change for host hooks: previously, Run forced Allow=true and
// Reason="verified" when gates.mode was "off" (the default). Host hooks that
// intentionally permit unverified termination when verification is skipped
// must now check Decision.Skipped / Decision.Status == "skipped" explicitly.
func Evaluate(ctx context.Context, in Input) Result {
	return Run(ctx, in).Decision
}

// Run is the MCP/host entry: one verify, then both the stop decision and the
// MCP payload. Callers that only need the decision use Evaluate.
//
// Allow is true only when mcp.Passed is true and in.GateOrigin != "invalid".
// When gates.mode is "off" (mcp.Status == "skipped"), Run returns Allow=false,
// StopDecision="CONTINUE", Skipped=true, and
// Reason="verification skipped (gate mode off)" so the host hook explicitly
// decides whether to allow unverified termination.
func Run(ctx context.Context, in Input) Outcome {
	now := time.Now().UTC().Format(time.RFC3339Nano)
	if in.SkipVerify {
		reason := in.SkipReason
		if reason == "" {
			reason = "stop gate skipped by host"
		}
		return Outcome{Decision: Result{
			OK: true, Allow: false, StopDecision: "CONTINUE", Skipped: true, SkipReason: reason,
			TaskID: in.TaskID, Reason: reason, VerifiedAt: now,
		}}
	}
	if in.Store == nil {
		return Outcome{Decision: Result{
			OK: false, Allow: false, StopDecision: "CONTINUE", Skipped: true,
			SkipReason: "DevCouncil store unavailable",
			TaskID:     in.TaskID, Reason: "DevCouncil store unavailable",
			VerifiedAt: now,
		}}
	}
	if in.TaskID == "" {
		return Outcome{Decision: Result{
			OK: false, Allow: false, StopDecision: "CONTINUE", Skipped: true,
			SkipReason: "no task_id", Reason: "no task_id", VerifiedAt: now,
		}}
	}
	gateMode := in.GateMode
	if in.GateOrigin == "invalid" {
		gateMode = "enforce"
	} else if gateMode == "" {
		gateMode = "off"
	}
	coveragePath := in.CoveragePath
	if coveragePath == "" && in.Root != "" {
		verifyCfg := verify.LoadVerificationConfig(in.Root)
		if verifyCfg.Err == "" && verifyCfg.DiffCoverage.Command == "" && verifyCfg.DiffCoverage.ProfilePath != "" {
			if resolved, _, ok := verify.ResolveConfiguredCoveragePath(in.Root, verifyCfg.DiffCoverage.ProfilePath); ok {
				coveragePath = resolved
			}
		}
	}
	// Passed through as asked. VerifyTask refuses an isolation it cannot
	// provide, which lands below as a skipped, non-allowing decision.
	mcp, gaps, err := verify.VerifyTask(ctx, in.Root, in.Store, in.TaskID, verify.GateState{
		Mode: gateMode, Origin: in.GateOrigin, ConfigPath: in.GateConfigPath, Error: in.GateConfigError,
	}, in.Sandbox, coveragePath)
	if err != nil {
		return Outcome{Decision: Result{
			OK: false, Allow: false, StopDecision: "CONTINUE", Skipped: true,
			SkipReason: "verify could not run: " + err.Error(),
			TaskID:     in.TaskID, Reason: err.Error(), VerifiedAt: now,
		}}
	}
	actions := make([]string, 0, len(mcp.NextActions))
	for _, a := range mcp.NextActions {
		actions = append(actions, a.Action)
	}
	blocking := 0
	for _, g := range gaps {
		if g.Blocking {
			blocking++
		}
	}
	allow := mcp.Passed && in.GateOrigin != "invalid"
	reason := "verified"
	stopDecision := "TERMINATE"
	skipped := false
	skipReason := ""
	if !allow {
		stopDecision = "CONTINUE"
		if mcp.Status == "skipped" {
			reason = "verification skipped (gate mode off)"
			skipped = true
			skipReason = reason
		} else {
			reason = "blocked by verification"
		}
	}
	return Outcome{
		Decision: Result{
			OK: true, Allow: allow, StopDecision: stopDecision, Reason: reason, TaskID: in.TaskID,
			Status: mcp.Status, BlockingGapCount: blocking,
			Skipped: skipped, SkipReason: skipReason,
			VerifiedAt: now, NextActions: actions,
		},
		MCP:  mcp,
		Gaps: gaps,
	}
}
