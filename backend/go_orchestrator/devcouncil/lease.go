package devcouncil

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"strings"
	"time"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/gatescfg"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/stopgate"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil/verify"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/policy"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/proc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/repomap"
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

// RemoteCollision matches Waylode's MCP `remote_collisions` schema, including
// capability-negotiated symbol collision fields.
type RemoteCollision struct {
	Path              string   `json:"path"`
	SpaceID           string   `json:"space_id"`
	TeammateHandle    string   `json:"teammate_handle"`
	Account           string   `json:"account,omitempty"`
	DeviceID          string   `json:"device_id,omitempty"`
	Branch            string   `json:"branch,omitempty"`
	Lane              string   `json:"lane,omitempty"`
	RepoHash          string   `json:"repo_hash,omitempty"`
	CollisionKind     string   `json:"collision_kind,omitempty"`
	MatchedSymbols    []string `json:"matched_symbols,omitempty"`
	UntrustedMetadata bool     `json:"untrusted_metadata,omitempty"`
}

// RemoteBlast matches Waylode's MCP `remote_blast` schema, preserving
// `source_symbol` and `target_symbol` from walked code-graph edges.
type RemoteBlast struct {
	Path              string   `json:"path"`
	BecauseOf         []string `json:"because_of"`
	SpaceID           string   `json:"space_id"`
	TeammateHandle    string   `json:"teammate_handle"`
	Branch            string   `json:"branch,omitempty"`
	Lane              string   `json:"lane,omitempty"`
	SourceSymbol      string   `json:"source_symbol,omitempty"`
	TargetSymbol      string   `json:"target_symbol,omitempty"`
	CollisionKind     string   `json:"collision_kind,omitempty"`
	MatchedSymbols    []string `json:"matched_symbols,omitempty"`
	UntrustedMetadata bool     `json:"untrusted_metadata,omitempty"`
}

// RemoteCollisionReport is the subset of Waylode's `waylode_collision_risk`
// response relevant to pre-checkout symbol overlap checks.
type RemoteCollisionReport struct {
	RemoteCollisions []RemoteCollision `json:"remote_collisions,omitempty"`
	RemoteBlast      []RemoteBlast     `json:"remote_blast,omitempty"`
	RemoteBlastError string            `json:"remote_blast_error,omitempty"`
}

// RemoteCollisionChecker queries Waylode's MCP collision endpoint for remote
// symbol overlaps on `repoRoot` and `plannedPaths`.
type RemoteCollisionChecker func(ctx context.Context, repoRoot string, plannedPaths []string) (*RemoteCollisionReport, error)

// ErrRemoteCollisionCheckerUnavailable is returned when `waylode-mcp` cannot
// be located on PATH (or at a configured binary path). In `enforce` mode this
// fails closed unless explicitly opted out via `.devcouncil/config.yaml`.
var ErrRemoteCollisionCheckerUnavailable = errors.New("waylode-mcp binary not found")

// CollisionWaiver authorizes proceeding past a blocking remote collision or
// degraded collision checker with human provenance persisted to dcstore.
type CollisionWaiver struct {
	Reason   string `json:"reason"`
	Approver string `json:"approver"`
}

// Valid reports whether the waiver carries both a non-empty reason and approver.
func (w *CollisionWaiver) Valid() bool {
	return w != nil && strings.TrimSpace(w.Reason) != "" && strings.TrimSpace(w.Approver) != ""
}

const (
	waylodeCollisionTimeout     = 5 * time.Second
	waylodeCollisionOutputLimit = 2 << 20 // 2 MiB
	collisionWaiverEvidenceKind = "remote_collision_waiver"
)

// WaylodeMCPCollisionChecker queries `waylode-mcp call waylode_collision_risk`
// passing `repo_path` and `planned_paths`. It resolves `waylode-mcp` via
// proc.ResolveComponent (refusing repository-local binaries and symlinks on
// PATH). When `waylode-mcp` is absent it returns
// ErrRemoteCollisionCheckerUnavailable so callers in enforce mode fail closed.
func WaylodeMCPCollisionChecker(ctx context.Context, repoRoot string, plannedPaths []string) (*RemoteCollisionReport, error) {
	if strings.TrimSpace(repoRoot) == "" {
		return nil, nil
	}
	binPath, err := proc.ResolveComponent("waylode-mcp", repoRoot, proc.EnvOverride("WAYLODE_MCP_BIN"))
	if err != nil {
		if errors.Is(err, exec.ErrNotFound) {
			return nil, fmt.Errorf("%w: %v", ErrRemoteCollisionCheckerUnavailable, err)
		}
		return nil, err
	}
	return WaylodeMCPCollisionCheckerWithBinary(ctx, binPath, repoRoot, plannedPaths)
}

// WaylodeMCPCollisionCheckerWithBinary runs the specified `waylode-mcp` binary
// with `repo_path` and normalized `planned_paths`.
func WaylodeMCPCollisionCheckerWithBinary(ctx context.Context, binPath, repoRoot string, plannedPaths []string) (*RemoteCollisionReport, error) {
	if strings.TrimSpace(repoRoot) == "" {
		return nil, nil
	}
	if strings.TrimSpace(binPath) == "" {
		return nil, ErrRemoteCollisionCheckerUnavailable
	}
	resolvedBin, err := proc.ResolveComponent("waylode-mcp", repoRoot, proc.Override{Path: binPath, Source: "waylode-mcp"})
	if err != nil {
		return nil, err
	}
	callCtx, cancel := context.WithTimeout(ctx, waylodeCollisionTimeout)
	defer cancel()

	normPaths := make([]string, 0, len(plannedPaths))
	planned := make([]dc.PlannedFile, 0, len(plannedPaths))
	for _, p := range plannedPaths {
		if norm := dc.NormalizePlanPath(p); norm != "" {
			normPaths = append(normPaths, norm)
			planned = append(planned, dc.PlannedFile{Path: norm, AllowedChange: dc.ChangeModify})
		}
	}

	args := []string{"call", "waylode_collision_risk", "repo_path=" + repoRoot}
	if len(normPaths) > 0 {
		if encoded, err := json.Marshal(normPaths); err == nil {
			args = append(args, "planned_paths="+string(encoded))
		}
	}

	// resolvedBin is validated via proc.ResolveComponent (refusing repository-local
	// binaries on PATH) and invoked directly without a shell.
	// #nosec G204 -- resolvedBin is a validated waylode-mcp binary path.
	// nosemgrep: go.lang.security.audit.dangerous-exec-command
	cmd := exec.CommandContext(callCtx, resolvedBin, args...)
	proc.EnforceSubprocessInvariants(cmd)
	stdout := &proc.CappedBuffer{Limit: waylodeCollisionOutputLimit}
	cmd.Stdout = stdout
	err, timedOut := proc.RunBounded(callCtx, func() error { return cmd.Run() })
	if timedOut {
		return nil, context.DeadlineExceeded
	}
	partialExit := false
	// waylode-mcp exits with code 3 when an answer is partial (still valid JSON).
	if err != nil {
		var exitErr *exec.ExitError
		if !errors.As(err, &exitErr) || exitErr.ExitCode() != 3 {
			return nil, err
		}
		partialExit = true
	}
	if stdout.Overflowed() {
		return nil, errors.New("waylode-mcp collision output exceeded byte limit")
	}
	var report *RemoteCollisionReport
	if err := json.Unmarshal(stdout.Bytes(), &report); err != nil {
		return nil, err
	}
	if report == nil {
		return nil, errors.New("waylode-mcp returned invalid JSON: expected object, got null")
	}
	if partialExit && strings.TrimSpace(report.RemoteBlastError) == "" {
		report.RemoteBlastError = "waylode-mcp returned partial collision results (exit code 3)"
	}
	return filterCollisionReportForPlanned(repoRoot, report, planned), nil
}

func filterCollisionReportForPlanned(repoRoot string, report *RemoteCollisionReport, planned []dc.PlannedFile) *RemoteCollisionReport {
	if report == nil {
		return nil
	}
	filtered := &RemoteCollisionReport{RemoteBlastError: report.RemoteBlastError}
	if len(planned) == 0 {
		return filtered
	}
	judge := policy.NewScopeJudge(repoRoot)
	matchesPlanned := func(path string) bool {
		norm := dc.NormalizePlanPath(path)
		if norm == "" {
			return false
		}
		editable, readOnly := judge.Scope(norm, planned)
		return editable || readOnly
	}
	for _, rc := range report.RemoteCollisions {
		if matchesPlanned(rc.Path) {
			filtered.RemoteCollisions = append(filtered.RemoteCollisions, rc)
		}
	}
	for _, rb := range report.RemoteBlast {
		if matchesPlanned(rb.Path) {
			filtered.RemoteBlast = append(filtered.RemoteBlast, rb)
			continue
		}
		for _, cause := range rb.BecauseOf {
			if matchesPlanned(cause) {
				filtered.RemoteBlast = append(filtered.RemoteBlast, rb)
				break
			}
		}
	}
	return filtered
}

func isBlockingRemoteCollision(rc RemoteCollision) bool {
	kind := strings.TrimSpace(rc.CollisionKind)
	return kind == "" || kind == "shared_symbol" || kind == "contended_line"
}

func isBlockingRemoteBlast(rb RemoteBlast) bool {
	kind := strings.TrimSpace(rb.CollisionKind)
	return kind != "disjoint_symbols"
}

func hasBlockingRemoteSymbolCollision(report *RemoteCollisionReport) bool {
	if report == nil {
		return false
	}
	if strings.TrimSpace(report.RemoteBlastError) != "" {
		return true
	}
	for _, rc := range report.RemoteCollisions {
		if isBlockingRemoteCollision(rc) {
			return true
		}
	}
	for _, rb := range report.RemoteBlast {
		if isBlockingRemoteBlast(rb) {
			return true
		}
	}
	return false
}

// BlockingRemoteCollisionPaths returns the deduplicated repository paths from
// blocking remote collisions and matched remote blast entries.
func BlockingRemoteCollisionPaths(report *RemoteCollisionReport) []string {
	if report == nil {
		return nil
	}
	seen := make(map[string]struct{})
	var paths []string
	add := func(p string) {
		norm := dc.NormalizePlanPath(p)
		if norm == "" {
			return
		}
		if _, dup := seen[norm]; dup {
			return
		}
		seen[norm] = struct{}{}
		paths = append(paths, norm)
	}
	for _, rc := range report.RemoteCollisions {
		if isBlockingRemoteCollision(rc) {
			add(rc.Path)
		}
	}
	for _, rb := range report.RemoteBlast {
		if isBlockingRemoteBlast(rb) {
			add(rb.Path)
		}
	}
	return paths
}

func attachRemoteCollisionReport(payload map[string]any, report *RemoteCollisionReport) map[string]any {
	if report == nil {
		return payload
	}
	if len(report.RemoteCollisions) > 0 {
		payload["remote_collisions"] = report.RemoteCollisions
	}
	if len(report.RemoteBlast) > 0 {
		payload["remote_blast"] = report.RemoteBlast
	}
	if strings.TrimSpace(report.RemoteBlastError) != "" {
		payload["remote_blast_error"] = report.RemoteBlastError
	}
	return payload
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
	// CollisionChecker, when set, checks Waylode's remote symbol collision
	// endpoint before acquiring a task lease. When nil and Root is non-empty,
	// Checkout falls back to WaylodeMCPCollisionChecker if `waylode-mcp` is
	// installed.
	CollisionChecker RemoteCollisionChecker
	// RemoteOwnership, when set, connects task checkout to live remote symbol
	// edits observed via the realtime delta stream.
	RemoteOwnership *RemoteOwnershipTracker
	// RejectOnRemoteConflict causes Checkout to reject (when !force) if an
	// active remote peer holds overlapping symbol edits on the task's planned
	// files. When false, conflicts are surfaced as warnings in the checkout
	// payload (or rejected automatically when GateMode resolves to enforce).
	RejectOnRemoteConflict bool
	// AreasProvider supplies authoritative DevMap subsystem areas (Map.Areas())
	// for orchestration context when a repo map is available.
	AreasProvider func() []repomap.AreaSummary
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

// remoteCollisionOptedOut reports whether `.devcouncil/config.yaml` explicitly
// opted out of remote collision checks (offline / single-developer mode) in a
// valid configuration. An invalid config never opts out.
func (s *LeaseService) remoteCollisionOptedOut() bool {
	if strings.TrimSpace(s.Root) == "" {
		return false
	}
	snap := gatescfg.Resolve(s.Root)
	return snap.VerificationOrigin != gatescfg.OriginInvalid && snap.RemoteCollisionOptOut
}

// Checkout acquires a lease and returns the Python MCP checkout payload shape.
// Plain force=true only revokes local task leases and does not bypass remote
// symbol collisions or degraded collision checks; use CheckoutWithWaiver to
// supply an explicit audited collision waiver.
func (s *LeaseService) Checkout(ctx context.Context, taskID, clientID, agent string, force bool) map[string]any {
	return s.CheckoutWithWaiver(ctx, taskID, clientID, agent, force, nil)
}

// CheckoutWithWaiver acquires a task lease, enforcing fail-closed remote
// collision checks in enforce mode and persisting any accepted collision waiver
// via store.Client.EvidenceAppend linked to the task and its active requirements.
func (s *LeaseService) CheckoutWithWaiver(ctx context.Context, taskID, clientID, agent string, force bool, waiver *CollisionWaiver) map[string]any {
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

	gate := s.GateState()
	optedOut := s.remoteCollisionOptedOut()
	allPlanned := task.Domain().AllPlannedFiles()
	plannedPaths := make([]string, 0, len(allPlanned))
	for _, pf := range allPlanned {
		if norm := dc.NormalizePlanPath(pf.Path); norm != "" {
			plannedPaths = append(plannedPaths, norm)
		}
	}

	var remoteReport *RemoteCollisionReport
	var checkErr error
	if gate.Mode != gatescfg.ModeOff && !optedOut && len(plannedPaths) > 0 {
		if checker := s.collisionChecker(); checker != nil {
			var report *RemoteCollisionReport
			report, checkErr = checker(ctx, s.Root, plannedPaths)
			if checkErr == nil && report != nil {
				remoteReport = filterCollisionReportForPlanned(s.Root, report, allPlanned)
			}
		}
	}

	owner := clientID
	if owner == "" {
		owner = "devcouncil"
	}

	var remoteConflicts []RemoteLeaseConflict
	if s.RemoteOwnership != nil && !optedOut && len(plannedPaths) > 0 {
		remoteConflicts = s.RemoteOwnership.ConflictsForPaths(owner, plannedPaths)
	}

	enforceRemote := gate.Mode == gatescfg.ModeEnforce
	blockingWaylodeErr := enforceRemote && checkErr != nil
	blockingWaylodeCollision := enforceRemote && checkErr == nil && hasBlockingRemoteSymbolCollision(remoteReport)
	blockingLiveConflict := len(remoteConflicts) > 0 && (s.RejectOnRemoteConflict || enforceRemote)

	var persistedWaiver map[string]any
	var persistedWaiverID int64
	if blockingWaylodeErr || blockingWaylodeCollision || blockingLiveConflict {
		// Same-client lease recovery still hands back the existing lease token
		// while surfacing current collision and blast error details.
		if held := s.heldBy(ctx, taskID, clientID); held != nil {
			payload := s.checkoutPayload(taskID, task, held)
			if len(remoteConflicts) > 0 {
				payload["remote_symbol_warnings"] = remoteConflicts
			}
			if checkErr != nil {
				payload["remote_collision_error"] = checkErr.Error()
			}
			return attachRemoteCollisionReport(payload, remoteReport)
		}

		if !waiver.Valid() {
			if blockingWaylodeErr {
				code := "remote_collision_check_failed"
				if errors.Is(checkErr, ErrRemoteCollisionCheckerUnavailable) {
					code = "remote_collision_checker_unavailable"
				}
				return withGateConfigError(map[string]any{
					"ok":      false,
					"code":    code,
					"error":   fmt.Sprintf("Remote collision check failed for task %s: %v; plain force=true does not override remote collision gates — supply collision_waiver_reason and collision_waiver_approver.", taskID, checkErr),
					"task_id": taskID,
				}, gate)
			}
			if blockingWaylodeCollision {
				msg := fmt.Sprintf("Remote teammate is actively editing overlapping symbols or impacted files for task %s; plain force=true does not override remote collisions — supply collision_waiver_reason and collision_waiver_approver.", taskID)
				if strings.TrimSpace(remoteReport.RemoteBlastError) != "" && len(remoteReport.RemoteCollisions) == 0 && len(remoteReport.RemoteBlast) == 0 {
					msg = fmt.Sprintf("Remote collision blast check degraded for task %s (%s); plain force=true does not override remote collision gates — supply collision_waiver_reason and collision_waiver_approver.", taskID, remoteReport.RemoteBlastError)
				}
				payload := map[string]any{
					"ok":      false,
					"code":    "remote_symbol_collision",
					"error":   msg,
					"task_id": taskID,
				}
				return withGateConfigError(attachRemoteCollisionReport(payload, remoteReport), gate)
			}
			return withGateConfigError(map[string]any{
				"ok":               false,
				"code":             "remote_symbol_conflict",
				"error":            fmt.Sprintf("Active remote symbol edits conflict with planned files for task %s; plain force=true does not override remote conflicts — supply collision_waiver_reason and collision_waiver_approver.", taskID),
				"task_id":          taskID,
				"remote_conflicts": remoteConflicts,
				"applied_skills":   AppliedSkillNames(),
			}, gate)
		}

		waiverID, waiverMeta, werr := s.persistCollisionWaiver(ctx, taskID, clientID, agent, waiver, remoteReport, checkErr, remoteConflicts)
		if werr != nil {
			return withGateConfigError(map[string]any{
				"ok":      false,
				"code":    "waiver_persistence_failed",
				"error":   fmt.Sprintf("Could not persist collision waiver for task %s: %v", taskID, werr),
				"task_id": taskID,
			}, gate)
		}
		persistedWaiverID = waiverID
		persistedWaiver = waiverMeta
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
			return attachRemoteCollisionReport(s.checkoutPayload(taskID, task, held), remoteReport)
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
	if checkErr != nil {
		payload["remote_collision_error"] = checkErr.Error()
		if errors.Is(checkErr, ErrRemoteCollisionCheckerUnavailable) {
			payload["remote_collision_checker_unavailable"] = true
		}
	}
	if persistedWaiverID > 0 {
		payload["collision_waiver_id"] = persistedWaiverID
		payload["collision_waiver"] = persistedWaiver
	}
	return attachRemoteCollisionReport(payload, remoteReport)
}

func (s *LeaseService) persistCollisionWaiver(
	ctx context.Context,
	taskID, clientID, agent string,
	waiver *CollisionWaiver,
	report *RemoteCollisionReport,
	checkErr error,
	conflicts []RemoteLeaseConflict,
) (int64, map[string]any, error) {
	linked, reqErr := s.Store.Requirements(ctx, taskID)
	if reqErr != nil {
		return 0, nil, fmt.Errorf("load active requirements: %w", reqErr)
	}
	reqIDs := make([]string, 0, len(linked.Requirements))
	for _, req := range linked.Requirements {
		if strings.TrimSpace(req.ID) != "" {
			reqIDs = append(reqIDs, req.ID)
		}
	}

	record := map[string]any{
		"task_id":         taskID,
		"client_id":       clientID,
		"agent":           agent,
		"reason":          strings.TrimSpace(waiver.Reason),
		"approver":        strings.TrimSpace(waiver.Approver),
		"recorded_at":     time.Now().UTC().Format(time.RFC3339Nano),
		"requirement_ids": reqIDs,
	}
	if checkErr != nil {
		record["check_error"] = checkErr.Error()
	}
	if report != nil {
		if len(report.RemoteCollisions) > 0 {
			record["remote_collisions"] = report.RemoteCollisions
		}
		if len(report.RemoteBlast) > 0 {
			record["remote_blast"] = report.RemoteBlast
		}
		if strings.TrimSpace(report.RemoteBlastError) != "" {
			record["remote_blast_error"] = report.RemoteBlastError
		}
	}
	if len(conflicts) > 0 {
		record["remote_conflicts"] = conflicts
	}

	encoded, err := json.Marshal(record)
	if err != nil {
		return 0, nil, err
	}

	var waiverIDs []int64
	if len(reqIDs) == 0 {
		id, err := s.Store.EvidenceAppend(ctx, collisionWaiverEvidenceKind, taskID, "", "", encoded)
		if err != nil {
			return 0, nil, err
		}
		waiverIDs = append(waiverIDs, id)
	} else {
		for _, reqID := range reqIDs {
			id, err := s.Store.EvidenceAppend(ctx, collisionWaiverEvidenceKind, taskID, reqID, "", encoded)
			if err != nil {
				return 0, nil, err
			}
			waiverIDs = append(waiverIDs, id)
		}
	}

	meta := map[string]any{
		"waiver_id":       waiverIDs[0],
		"waiver_ids":      waiverIDs,
		"reason":          strings.TrimSpace(waiver.Reason),
		"approver":        strings.TrimSpace(waiver.Approver),
		"requirement_ids": reqIDs,
	}
	return waiverIDs[0], meta, nil
}

func (s *LeaseService) persistedCollisionWaiverID(ctx context.Context, taskID string) (int64, bool, error) {
	if s.Store == nil {
		return 0, false, nil
	}
	rows, _, err := s.Store.EvidenceList(ctx, taskID)
	if err != nil {
		return 0, false, err
	}
	for _, row := range rows {
		if row.Type != collisionWaiverEvidenceKind {
			continue
		}
		var doc struct {
			Reason   string `json:"reason"`
			Approver string `json:"approver"`
		}
		if json.Unmarshal([]byte(row.DataJSON), &doc) == nil &&
			strings.TrimSpace(doc.Reason) != "" && strings.TrimSpace(doc.Approver) != "" {
			return row.ID, true, nil
		}
	}
	return 0, false, nil
}

// CheckRemoteCollisionsForVerify evaluates Waylode and live RemoteOwnership
// collisions for taskID during verification, honoring explicit `.devcouncil/config.yaml`
// opt-out and persisted collision waivers in dcstore.
func (s *LeaseService) CheckRemoteCollisionsForVerify(ctx context.Context, taskID string) (*stopgate.RemoteCollisionResult, error) {
	if s == nil || s.Store == nil || s.remoteCollisionOptedOut() {
		return nil, nil
	}
	task, err := s.Store.Task(ctx, taskID)
	if err != nil || task == nil {
		return nil, err
	}
	allPlanned := task.Domain().AllPlannedFiles()
	plannedPaths := make([]string, 0, len(allPlanned))
	for _, pf := range allPlanned {
		if norm := dc.NormalizePlanPath(pf.Path); norm != "" {
			plannedPaths = append(plannedPaths, norm)
		}
	}
	if len(plannedPaths) == 0 {
		return nil, nil
	}

	waiverID, waived, werr := s.persistedCollisionWaiverID(ctx, taskID)
	if werr != nil {
		return &stopgate.RemoteCollisionResult{
			DegradedCode:   "remote_collision_degraded",
			DegradedReason: "could not read persisted collision waivers: " + werr.Error(),
		}, nil
	}

	res := &stopgate.RemoteCollisionResult{
		Waived:   waived,
		WaiverID: waiverID,
	}

	if checker := s.collisionChecker(); checker != nil {
		report, checkErr := checker(ctx, s.Root, plannedPaths)
		if checkErr != nil {
			if errors.Is(checkErr, ErrRemoteCollisionCheckerUnavailable) {
				res.DegradedCode = "remote_collision_checker_unavailable"
			} else {
				res.DegradedCode = "remote_collision_check_failed"
			}
			res.DegradedReason = checkErr.Error()
		} else if report != nil {
			filtered := filterCollisionReportForPlanned(s.Root, report, allPlanned)
			if strings.TrimSpace(filtered.RemoteBlastError) != "" {
				res.DegradedCode = "remote_blast_error"
				res.DegradedReason = filtered.RemoteBlastError
			}
			for _, rc := range filtered.RemoteCollisions {
				if isBlockingRemoteCollision(rc) {
					res.BlockingCollisions = append(res.BlockingCollisions, stopgate.RemoteCollisionFinding{
						Path:           rc.Path,
						CollisionKind:  rc.CollisionKind,
						MatchedSymbols: append([]string(nil), rc.MatchedSymbols...),
						TeammateHandle: rc.TeammateHandle,
						DeviceID:       rc.DeviceID,
					})
				}
			}
			for _, rb := range filtered.RemoteBlast {
				if isBlockingRemoteBlast(rb) {
					res.BlockingCollisions = append(res.BlockingCollisions, stopgate.RemoteCollisionFinding{
						Path:           rb.Path,
						CollisionKind:  rb.CollisionKind,
						MatchedSymbols: append([]string(nil), rb.MatchedSymbols...),
						SourceSymbol:   rb.SourceSymbol,
						TargetSymbol:   rb.TargetSymbol,
						TeammateHandle: rb.TeammateHandle,
						IsBlast:        true,
					})
				}
			}
		}
	}

	if s.RemoteOwnership != nil {
		selfID := ""
		if active := s.activeLease(ctx, taskID); active != nil {
			selfID = active.Owner
		}
		for _, c := range s.RemoteOwnership.ConflictsForPaths(selfID, plannedPaths) {
			res.BlockingCollisions = append(res.BlockingCollisions, stopgate.RemoteCollisionFinding{
				Path:           c.Path,
				CollisionKind:  "shared_symbol",
				MatchedSymbols: append([]string(nil), c.Symbols...),
				TeammateHandle: c.Handle,
				DeviceID:       c.DeviceID,
			})
		}
	}

	if res.DegradedCode == "" && res.DegradedReason == "" && len(res.BlockingCollisions) == 0 {
		return nil, nil
	}
	return res, nil
}

func (s *LeaseService) collisionChecker() RemoteCollisionChecker {
	if s.CollisionChecker != nil {
		return s.CollisionChecker
	}
	if strings.TrimSpace(s.Root) == "" {
		return nil
	}
	return WaylodeMCPCollisionChecker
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
	payload := map[string]any{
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
	}
	if s.AreasProvider != nil {
		if areas := s.AreasProvider(); len(areas) > 0 {
			payload["subsystem_areas"] = areas
		}
	}
	return withGateConfigError(payload, gate)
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
