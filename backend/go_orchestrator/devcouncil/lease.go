package devcouncil

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
)

const DefaultLeaseTTL = 15 * time.Minute

// AllowedNextTools names the tools an agent may call next for a task in the
// given status. A task that is already checked out may reach for any served
// tool; one that is not must check out first.
//
// The list is derived from the registry rather than spelled again here. It used
// to mirror Python integrations/mcp/util.allowed_next_tools, and it still named
// that host's surface — devcouncil_read_file, devcouncil_get_evidence,
// devcouncil_run_command, devcouncil_apply_patch, devcouncil_write_file,
// devcouncil_update_task_scope — so six of the eight tools handed to an agent on
// every successful checkout were served by nothing. That is the same
// GAP-P7-NEXT-TOOLS-DRIFT the verify path was corrected for; this path kept its
// copy because, unlike verify's, nothing held it to the registry.
//
// Which eight is not an arbitrary choice restated here: it is the set
// ServedToolNames reports, on the rationale already written down in
// allowed_next_tools_test.go — every tool this host serves is one an agent may
// legitimately reach for, so withholding one would be a restriction the next
// person to add a tool has to rediscover.
func AllowedNextTools(status string) []string {
	switch status {
	case "planned", "in_progress", "blocked", "verified", "done":
		return ServedToolNames()
	default:
		return []string{"devcouncil_checkout_task"}
	}
}

// AppliedSkillNames is the Phase-4 default skill set returned on checkout.
// Full selection is Phase 5+; golden fixtures record this fixed list.
func AppliedSkillNames() []string {
	return []string{
		"core-engineering",
		"devcouncil",
		"devcouncil-hero-loop",
		"devcouncil-verification",
		"devmap",
		"devmap-debugging",
		"devmap-exploring",
		"devmap-impact",
		"devmap-refactoring",
	}
}

// LeaseService talks to dcstore for task/lease verbs the MCP surface needs.
type LeaseService struct {
	Store    *store.Client
	LeaseTTL time.Duration
	// Root is the project whose .devcouncil/config.yaml names the gate mode.
	// The mode is read from it on every call, never once per process.
	Root string
	// GateMode, when set, pins the mode and Root is not consulted. It is for a
	// caller that has already decided (a test, an embedder); leave it empty to
	// follow the config.
	GateMode string
	// RemoteOwnership, when set, connects task checkout to live remote symbol
	// edits observed via the realtime delta stream.
	RemoteOwnership *RemoteOwnershipTracker
	// RejectOnRemoteConflict causes Checkout to reject (when !force) if an
	// active remote peer holds overlapping symbol edits on the task's planned
	// files. When false, conflicts are surfaced as warnings in the checkout
	// payload (or rejected automatically when GateMode resolves to enforce).
	RejectOnRemoteConflict bool
}

func (s *LeaseService) ttl() time.Duration {
	if s.LeaseTTL <= 0 {
		return DefaultLeaseTTL
	}
	return s.LeaseTTL
}

// GateState resolves the gate mode for this call: the pinned GateMode if one
// was set, otherwise the config under Root as it is now. A config that is
// present but unreadable resolves to enforce with origin invalid.
func (s *LeaseService) GateState() verify.GateState {
	if s.GateMode != "" {
		mode, origin := gatescfg.Normalize(s.GateMode)
		state := verify.GateState{Mode: mode, Origin: origin}
		if origin == gatescfg.OriginInvalid {
			state.Error = fmt.Sprintf("unknown gate mode %q (want off, advisory, or enforce)", s.GateMode)
		}
		return state
	}
	if s.Root == "" {
		return verify.GateState{Mode: gatescfg.ModeOff, Origin: gatescfg.OriginDefault}
	}
	snap := gatescfg.Resolve(s.Root)
	return verify.GateState{
		Mode: snap.VerificationMode, Origin: snap.VerificationOrigin,
		ConfigPath: snap.ConfigPath, Error: snap.Error,
	}
}

// withGateConfigError adds the gate fields to a payload when the config was
// bad. A healthy config adds nothing, so existing payload shapes are unchanged.
func withGateConfigError(payload map[string]any, state verify.GateState) map[string]any {
	if state.Origin == gatescfg.OriginInvalid {
		payload["gate_mode"] = state.Mode
		payload["gate_mode_origin"] = state.Origin
		payload["gate_mode_error"] = state.Error
	}
	return payload
}

// Checkout acquires a lease and returns the Python MCP checkout payload shape.
func (s *LeaseService) Checkout(ctx context.Context, taskID, clientID, agent string, force bool) map[string]any {
	if s.Store == nil {
		return map[string]any{"ok": false, "error": "DevCouncil state is unavailable in this directory.", "code": "not_initialized"}
	}
	task, err := s.Store.Task(ctx, taskID)
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error(), "code": "store_error"}
	}
	if task == nil {
		return map[string]any{"ok": false, "error": fmt.Sprintf("Task %s not found.", taskID), "code": "not_found", "task_id": taskID}
	}

	owner := clientID
	if owner == "" {
		owner = "devcouncil"
	}

	var remoteConflicts []RemoteLeaseConflict
	if s.RemoteOwnership != nil && len(task.PlannedFiles) > 0 {
		plannedPaths := make([]string, 0, len(task.PlannedFiles))
		for _, pf := range task.PlannedFiles {
			if pf.Path != "" {
				plannedPaths = append(plannedPaths, pf.Path)
			}
		}
		remoteConflicts = s.RemoteOwnership.ConflictsForPaths(owner, plannedPaths)
		if len(remoteConflicts) > 0 && !force {
			reject := s.RejectOnRemoteConflict || s.GateState().Mode == gatescfg.ModeEnforce
			if reject {
				return map[string]any{
					"ok":               false,
					"code":             "remote_symbol_conflict",
					"error":            fmt.Sprintf("Active remote symbol edits conflict with planned files for task %s", taskID),
					"task_id":          taskID,
					"remote_conflicts": remoteConflicts,
					"applied_skills":   AppliedSkillNames(),
				}
			}
		}
	}

	// Named before it is taken, so a forced checkout can say whose lease it
	// revoked. Informational: the acquire itself is the authority.
	var revoked string
	if force {
		if prior := s.activeLease(ctx, taskID); prior != nil {
			revoked = prior.Owner
		}
	}
	lease, err := s.Store.Acquire(ctx, store.AcquireRequest{
		TaskID: taskID, Owner: owner, Agent: agent, ClientID: clientID,
		TTL: s.ttl(), Force: force,
	})
	var unavailable *store.TaskUnavailable
	if errors.As(err, &unavailable) {
		// The item was retired, archived or moved on between being read and
		// being leased (the store decides inside the acquire transaction).
		code := unavailable.Code
		if code == "no_such_task" {
			code = "not_found"
		}
		return map[string]any{"ok": false, "code": code, "error": unavailable.Reason, "task_id": taskID}
	}
	var conflict *store.Conflict
	if errors.As(err, &conflict) {
		// The same client asking again holds the lease already: hand it back
		// rather than lock the holder out for the whole TTL (its own token is
		// the thing it lost, usually to a restarted session).
		if held := s.heldBy(ctx, taskID, clientID); held != nil {
			return s.checkoutPayload(taskID, task, held)
		}
		// Python lease_ops surfaces lease_conflict (not lease_held_by_other).
		return map[string]any{
			"ok":             false,
			"code":           "lease_conflict",
			"error":          fmt.Sprintf("Active lease already exists for task %s", taskID),
			"task_id":        taskID,
			"applied_skills": AppliedSkillNames(),
		}
	}
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error(), "code": "store_error", "task_id": taskID}
	}

	// Checking a task out is what makes it in progress. It is the same
	// revisioned edit the board makes, so a person sees the card move. Done only
	// from `ready`: a task that was already started (a lapsed lease taken
	// again) or that a person parked elsewhere is left where it is.
	moved, err := s.Store.MoveTaskStatus(ctx, taskID, store.StatusReady, store.StatusInProgress)
	if err != nil {
		// A lease on a task the board still shows as ready would be invisible
		// work. Give the lease back rather than hold it on a failed move.
		_, _ = s.Store.Release(ctx, taskID, lease.Token)
		return map[string]any{
			"ok": false, "code": "store_error", "task_id": taskID,
			"error": fmt.Sprintf("the lease was released because the task could not be marked in progress: %v", err),
		}
	}
	if moved {
		task.Status = store.StatusInProgress
	}
	payload := s.checkoutPayload(taskID, task, lease)
	if revoked != "" {
		payload["revoked_lease_owner"] = revoked
	}
	if len(remoteConflicts) > 0 {
		payload["remote_symbol_warnings"] = remoteConflicts
	}
	return payload
}

// activeLease returns the live lease on a task, or nil when there is none or
// the store could not say.
func (s *LeaseService) activeLease(ctx context.Context, taskID string) *store.Lease {
	leases, err := s.Store.ActiveLeases(ctx)
	if err != nil {
		return nil
	}
	for i := range leases {
		if leases[i].TaskID == taskID {
			return &leases[i]
		}
	}
	return nil
}

// heldBy returns the live lease on a task when it belongs to clientID.
func (s *LeaseService) heldBy(ctx context.Context, taskID, clientID string) *store.Lease {
	if clientID == "" {
		return nil
	}
	if lease := s.activeLease(ctx, taskID); lease != nil && lease.ClientID == clientID {
		return lease
	}
	return nil
}

// checkoutPayload is the success reply for a lease held on a task. The tool
// list is the served set whatever the task's status: a lease was just taken,
// and listing only devcouncil_checkout_task for a `ready` task sent the agent
// that held the lease back to check out again.
func (s *LeaseService) checkoutPayload(taskID string, task *store.Task, lease *store.Lease) map[string]any {
	planned := make([]map[string]any, 0, len(task.PlannedFiles))
	for _, pf := range task.PlannedFiles {
		entry := map[string]any{
			"path":           pf.Path,
			"allowed_change": string(pf.AllowedChange),
		}
		planned = append(planned, entry)
	}
	status := task.Status
	if status == "" {
		status = store.StatusReady
	}
	allowedCmds := task.AllowedCommands
	if allowedCmds == nil {
		allowedCmds = []string{}
	}
	expected := task.ExpectedTests
	if expected == nil {
		expected = []string{}
	}
	gate := s.GateState()
	return withGateConfigError(map[string]any{
		"ok":                 true,
		"task_id":            taskID,
		"lease_token":        lease.Token,
		"expires_at":         lease.ExpiresAt,
		"gate_mode":          gate.Mode,
		"status":             status,
		"blocking_gap_count": task.BlockingGapCount,
		"planned_files":      planned,
		"allowed_commands":   allowedCmds,
		"expected_tests":     expected,
		"allowed_next_tools": ServedToolNames(),
		"applied_skills":     AppliedSkillNames(),
		"prompt":             "",
		"semantic_context":   nil,
	}, gate)
}

// Renew extends a lease; expired returns the Python renew/verify shape.
func (s *LeaseService) Renew(ctx context.Context, taskID, token string) map[string]any {
	if s.Store == nil {
		return map[string]any{"ok": false, "error": "DevCouncil state is unavailable in this directory.", "code": "not_initialized"}
	}
	code, action, tool, err := s.Store.Diagnose(ctx, taskID, token)
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error(), "code": "store_error"}
	}
	if code == dc.LeaseExpired {
		return expiredLeasePayload(taskID)
	}
	if code != dc.LeaseValid {
		return map[string]any{
			"ok": false, "code": string(code), "error": fmt.Sprintf("lease not valid: %s", code),
			"task_id": taskID, "suggested_action": action, "suggested_tool": tool,
		}
	}
	lease, err := s.Store.Renew(ctx, taskID, token, s.ttl())
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error(), "code": "store_error"}
	}
	if lease == nil {
		return expiredLeasePayload(taskID)
	}
	return map[string]any{
		"ok": true, "task_id": taskID, "lease_token": lease.Token, "expires_at": lease.ExpiresAt,
	}
}

// Release ends a lease.
func (s *LeaseService) Release(ctx context.Context, taskID, token string) map[string]any {
	if s.Store == nil {
		return map[string]any{"ok": false, "error": "DevCouncil state is unavailable in this directory.", "code": "not_initialized"}
	}
	released, err := s.Store.Release(ctx, taskID, token)
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error(), "code": "store_error"}
	}
	if !released {
		// A token that does not hold the lease released nothing. Reporting that
		// as ok:true sent callers on believing the task was free.
		return map[string]any{
			"ok": false, "released": false, "task_id": taskID, "code": "lease_not_released",
			"error": "That token does not hold the lease on this task, so nothing was released.",
		}
	}
	return map[string]any{"ok": true, "released": true, "task_id": taskID}
}

// RequireLease returns nil when the token is valid, or an error payload.
func (s *LeaseService) RequireLease(ctx context.Context, taskID, token string) map[string]any {
	if s.Store == nil {
		return map[string]any{"ok": false, "error": "DevCouncil state is unavailable in this directory.", "code": "not_initialized"}
	}
	code, action, tool, err := s.Store.Diagnose(ctx, taskID, token)
	if err != nil {
		return map[string]any{"ok": false, "error": err.Error(), "code": "store_error"}
	}
	if code == dc.LeaseExpired {
		return expiredLeasePayload(taskID)
	}
	if code != dc.LeaseValid {
		return map[string]any{
			"ok": false, "code": string(code),
			"error":            fmt.Sprintf("lease not valid: %s", code),
			"task_id":          taskID,
			"suggested_action": action,
			"suggested_tool":   tool,
		}
	}
	return nil
}

func expiredLeasePayload(taskID string) map[string]any {
	return map[string]any{
		"ok":               false,
		"code":             string(dc.LeaseExpired),
		"error":            "Lease TTL expired. Check out the task again with devcouncil_checkout_task.",
		"hint":             "Renew only works before TTL expiry; call checkout again after expiry.",
		"suggested_action": "checkout_again",
		"suggested_tool":   "devcouncil_checkout_task",
		"task_id":          taskID,
	}
}

// PlannedEntries returns the task's planned files with their allowed_change, so
// get_diff can judge a path with the same read_only-wins judge the write gate and
// verification use. found is false for an unknown task.
func (s *LeaseService) PlannedEntries(ctx context.Context, taskID string) (entries []dc.PlannedFile, found bool, err error) {
	if s.Store == nil {
		return nil, false, errors.New("not initialized")
	}
	task, err := s.Store.Task(ctx, taskID)
	if err != nil {
		return nil, false, err
	}
	if task == nil {
		return nil, false, nil
	}
	return append([]dc.PlannedFile{}, task.PlannedFiles...), true, nil
}
