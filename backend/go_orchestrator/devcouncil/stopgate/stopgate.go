// Package stopgate is the host-facing verify entry. MCP (and any other host)
// calls Run; Evaluate is the decision-only half. The heavy work is delegated
// to package verify. A check that could not run is never a pass — skip reasons
// stay on the decision and never invent MCPResult.Passed.
package stopgate

import (
	"context"
	"fmt"
	"strings"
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
	// RemoteCollisionCheck, when set, runs a remote symbol collision check
	// during verification. Unwaived blocking collisions or checker failures
	// emit blocking `remote_symbol_collision` or `remote_collision_degraded`
	// gaps in `enforce` mode.
	RemoteCollisionCheck func(ctx context.Context) (*RemoteCollisionResult, error)
}

// RemoteCollisionFinding describes one active remote collision or blast overlap.
type RemoteCollisionFinding struct {
	Path           string
	CollisionKind  string
	MatchedSymbols []string
	SourceSymbol   string
	TargetSymbol   string
	TeammateHandle string
	DeviceID       string
	IsBlast        bool
}

// RemoteCollisionResult is the outcome of a remote collision check during verify.
type RemoteCollisionResult struct {
	BlockingCollisions []RemoteCollisionFinding
	DegradedCode       string
	DegradedReason     string
	Waived             bool
	WaiverID           int64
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
// Invariant: SkipVerify / store-unavailable / verify error → Allow=false with
// Skipped=true and an explicit reason. Never Allow=true because a check did
// not run.
func Evaluate(ctx context.Context, in Input) Result {
	return Run(ctx, in).Decision
}

// Run is the MCP/host entry: one verify, then both the stop decision and the
// MCP payload. Callers that only need the decision use Evaluate.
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
	// Passed through as asked. VerifyTask refuses an isolation it cannot
	// provide, which lands below as a skipped, non-allowing decision.
	mcp, gaps, err := verify.VerifyTask(ctx, in.Root, in.Store, in.TaskID, verify.GateState{
		Mode: gateMode, Origin: in.GateOrigin, ConfigPath: in.GateConfigPath, Error: in.GateConfigError,
	}, in.Sandbox, in.CoveragePath)
	if err != nil {
		return Outcome{Decision: Result{
			OK: false, Allow: false, StopDecision: "CONTINUE", Skipped: true,
			SkipReason: "verify could not run: " + err.Error(),
			TaskID:     in.TaskID, Reason: err.Error(), VerifiedAt: now,
		}}
	}
	if in.RemoteCollisionCheck != nil && gateMode != "off" {
		rcRes, rcErr := in.RemoteCollisionCheck(ctx)
		if rcErr != nil {
			if rcRes == nil {
				rcRes = &RemoteCollisionResult{}
			}
			if rcRes.DegradedCode == "" {
				rcRes.DegradedCode = "remote_collision_degraded"
			}
			if rcRes.DegradedReason == "" {
				rcRes.DegradedReason = rcErr.Error()
			}
		}
		if rcRes != nil && !rcRes.Waived {
			var added []verify.Gap
			blockingMode := gateMode == "enforce"
			hasCollisionGap := false
			hasDegradedGap := false
			if rcRes.DegradedCode != "" || rcRes.DegradedReason != "" {
				code := rcRes.DegradedCode
				if code == "" {
					code = "remote_collision_degraded"
				}
				reason := rcRes.DegradedReason
				if reason == "" {
					reason = "remote collision checker degraded"
				}
				added = append(added, verify.Gap{
					ID:             verify.StableGapID(in.TaskID, "remote_collision_degraded", code),
					Severity:       "high",
					GapType:        "remote_collision_degraded",
					TaskID:         in.TaskID,
					Description:    fmt.Sprintf("Remote collision check degraded (%s): %s", code, reason),
					Evidence:       []string{code, reason},
					RecommendedFix: "Restore waylode-mcp collision checker health, configure explicit offline opt-out in .devcouncil/config.yaml under gates.remote_collision, or record an explicit collision waiver.",
					Blocking:       blockingMode,
				})
				hasDegradedGap = true
				if blockingMode {
					mcp.DegradedReasons = append(mcp.DegradedReasons, code+": "+reason)
				}
			}
			for _, f := range rcRes.BlockingCollisions {
				ident := strings.Join([]string{f.Path, f.DeviceID, f.TeammateHandle, f.CollisionKind}, "|")
				var filePtr *string
				if strings.TrimSpace(f.Path) != "" {
					p := f.Path
					filePtr = &p
				}
				kind := strings.TrimSpace(f.CollisionKind)
				if kind == "" {
					if f.IsBlast {
						kind = "remote_blast"
					} else {
						kind = "shared_symbol"
					}
				}
				desc := fmt.Sprintf("Unwaived remote collision (%s) on %s", kind, f.Path)
				if f.TeammateHandle != "" {
					desc += fmt.Sprintf(" with teammate %s", f.TeammateHandle)
				} else if f.DeviceID != "" {
					desc += fmt.Sprintf(" with remote device %s", f.DeviceID)
				}
				ev := []string{f.Path, "collision_kind:" + kind}
				if len(f.MatchedSymbols) > 0 {
					ev = append(ev, "symbols:"+strings.Join(f.MatchedSymbols, ","))
				}
				if f.SourceSymbol != "" || f.TargetSymbol != "" {
					ev = append(ev, fmt.Sprintf("blast:%s->%s", f.SourceSymbol, f.TargetSymbol))
				}
				added = append(added, verify.Gap{
					ID:             verify.StableGapID(in.TaskID, "remote_symbol_collision", ident),
					Severity:       "high",
					GapType:        "remote_symbol_collision",
					TaskID:         in.TaskID,
					Description:    desc,
					Evidence:       ev,
					RecommendedFix: "Coordinate with the remote teammate or record an explicit collision waiver before verifying.",
					Blocking:       blockingMode,
					File:           filePtr,
				})
				hasCollisionGap = true
			}
			if len(added) > 0 {
				gaps = verify.NormalizeGaps(append(gaps, added...))
				blockingGaps := make([]verify.Gap, 0, len(gaps))
				for _, g := range gaps {
					if g.Blocking {
						blockingGaps = append(blockingGaps, g)
					}
				}
				mcp.BlockingGaps = blockingGaps
				mcp.NextActions, mcp.AdvisoryActions = verify.SplitNextActions(gaps)
				if blockingMode {
					mcp.Passed = false
					if hasCollisionGap {
						mcp.Status = "blocked"
					} else if hasDegradedGap && (mcp.Status == "verified" || mcp.Status == "") {
						mcp.Status = "degraded"
					}
				}
			}
		}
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
	allow := mcp.Passed && gateMode != "off" && in.GateOrigin != "invalid"
	if gateMode == "off" && in.GateOrigin != "invalid" {
		allow = true
	}
	reason := "verified"
	stopDecision := "TERMINATE"
	if !allow {
		reason = "blocked by verification"
		stopDecision = "CONTINUE"
	}
	return Outcome{
		Decision: Result{
			OK: true, Allow: allow, StopDecision: stopDecision, Reason: reason, TaskID: in.TaskID,
			Status: mcp.Status, BlockingGapCount: blocking,
			VerifiedAt: now, NextActions: actions,
		},
		MCP:  mcp,
		Gaps: gaps,
	}
}
