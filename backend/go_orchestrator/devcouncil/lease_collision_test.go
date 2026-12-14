package devcouncil_test

import (
	"context"
	"encoding/json"
	"errors"
	"path/filepath"
	"testing"

	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/dc/store"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/devcouncil"
	"github.com/bharathvbcr/DevCouncil/backend/go_orchestrator/testsupport"
)

func leaseServiceWithTask(t *testing.T, gateMode string, planned []dc.PlannedFile) *devcouncil.LeaseService {
	t.Helper()
	client := store.New(testsupport.DCStore(t), filepath.Join(t.TempDir(), "state.sqlite"))
	t.Cleanup(client.Close)
	if _, err := client.ActiveLeases(context.Background()); err != nil {
		t.Fatal(err)
	}
	scopeJSON, err := json.Marshal(map[string]any{"planned_files": planned})
	if err != nil {
		t.Fatal(err)
	}
	testsupport.SeedTask(t, client.DB, testsupport.TaskSeed{
		ID:     "T-SYM",
		Title:  "Update auth handler",
		Status: "ready",
		Scope:  string(scopeJSON),
	})
	return &devcouncil.LeaseService{
		Store:    client,
		Root:     t.TempDir(),
		GateMode: gateMode,
	}
}

func TestCheckoutSurfacesRemoteSymbolCollisionsInAdvisoryMode(t *testing.T) {
	svc := leaseServiceWithTask(t, "advisory", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "src/auth.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					CollisionKind:  "shared_symbol",
					MatchedSymbols: []string{"handle_login"},
				},
				{
					Path:           "src/unrelated.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "carol",
					CollisionKind:  "shared_symbol",
					MatchedSymbols: []string{"other_fn"},
				},
			},
			RemoteBlast: []devcouncil.RemoteBlast{
				{
					Path:           "src/caller.rs",
					BecauseOf:      []string{"src/auth.rs"},
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					SourceSymbol:   "login_route",
					TargetSymbol:   "handle_login",
					CollisionKind:  "shared_symbol",
					MatchedSymbols: []string{"login_route"},
				},
			},
		}, nil
	}

	got := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if got["ok"] != true {
		t.Fatalf("advisory checkout should succeed and warn, got %v", got)
	}
	collisions, ok := got["remote_collisions"].([]devcouncil.RemoteCollision)
	if !ok || len(collisions) != 1 {
		t.Fatalf("expected 1 filtered remote collision, got %#v", got["remote_collisions"])
	}
	if collisions[0].Path != "src/auth.rs" || collisions[0].CollisionKind != "shared_symbol" {
		t.Fatalf("unexpected collision: %+v", collisions[0])
	}
	if len(collisions[0].MatchedSymbols) != 1 || collisions[0].MatchedSymbols[0] != "handle_login" {
		t.Fatalf("expected matched symbol handle_login, got %+v", collisions[0].MatchedSymbols)
	}
	blasts, ok := got["remote_blast"].([]devcouncil.RemoteBlast)
	if !ok || len(blasts) != 1 || blasts[0].SourceSymbol != "login_route" || blasts[0].TargetSymbol != "handle_login" {
		t.Fatalf("expected remote_blast with preserved symbols, got %#v", got["remote_blast"])
	}
}

func TestCheckoutBlocksSharedSymbolCollisionInEnforceModeUnlessForced(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "src/auth.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					CollisionKind:  "shared_symbol",
					MatchedSymbols: []string{"handle_login"},
				},
			},
		}, nil
	}

	blocked := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blocked["ok"] != false || blocked["code"] != "remote_symbol_collision" {
		t.Fatalf("expected enforce mode to block shared_symbol collision, got %v", blocked)
	}

	// Plain force=true must NOT bypass remote symbol collisions without an explicit waiver.
	forcedNoWaiver := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", true)
	if forcedNoWaiver["ok"] != false || forcedNoWaiver["code"] != "remote_symbol_collision" {
		t.Fatalf("expected plain force=true without waiver to be rejected, got %v", forcedNoWaiver)
	}

	waived := svc.CheckoutWithWaiver(context.Background(), "T-SYM", "agent-1", "claude", true, &devcouncil.CollisionWaiver{
		Reason:   "Coordinated with bob on handle_login",
		Approver: "alice",
	})
	if waived["ok"] != true {
		t.Fatalf("expected explicit waiver to override remote_symbol_collision, got %v", waived)
	}
	if id, ok := waived["collision_waiver_id"].(int64); !ok || id <= 0 {
		t.Fatalf("expected persisted collision_waiver_id, got %#v", waived["collision_waiver_id"])
	}
	collisions, ok := waived["remote_collisions"].([]devcouncil.RemoteCollision)
	if !ok || len(collisions) != 1 || collisions[0].Path != "src/auth.rs" ||
		len(collisions[0].MatchedSymbols) != 1 || collisions[0].MatchedSymbols[0] != "handle_login" {
		t.Fatalf("waived checkout should preserve remote_collisions details, got %#v", waived["remote_collisions"])
	}
}

func TestCheckoutAllowsDisjointSymbolsInEnforceMode(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "src/auth.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					CollisionKind:  "disjoint_symbols",
				},
			},
		}, nil
	}

	got := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if got["ok"] != true {
		t.Fatalf("disjoint_symbols notice must not block enforce checkout, got %v", got)
	}
	collisions, ok := got["remote_collisions"].([]devcouncil.RemoteCollision)
	if !ok || len(collisions) != 1 || collisions[0].CollisionKind != "disjoint_symbols" {
		t.Fatalf("expected disjoint_symbols notice surfaced, got %#v", got["remote_collisions"])
	}
}

func TestCheckoutFailsClosedWhenCheckerErrorsInEnforceMode(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return nil, errors.New("waylode daemon unreachable")
	}

	blocked := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blocked["ok"] != false || blocked["code"] != "remote_collision_check_failed" {
		t.Fatalf("expected enforce mode to fail closed on checker error, got %v", blocked)
	}

	// Plain force=true must NOT bypass a failed collision checker without an explicit waiver.
	forcedNoWaiver := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", true)
	if forcedNoWaiver["ok"] != false || forcedNoWaiver["code"] != "remote_collision_check_failed" {
		t.Fatalf("expected plain force=true without waiver to be rejected, got %v", forcedNoWaiver)
	}

	waived := svc.CheckoutWithWaiver(context.Background(), "T-SYM", "agent-1", "claude", true, &devcouncil.CollisionWaiver{
		Reason:   "Waylode daemon maintenance window verified with team",
		Approver: "alice",
	})
	if waived["ok"] != true {
		t.Fatalf("expected explicit waiver to override checker error, got %v", waived)
	}
	if id, ok := waived["collision_waiver_id"].(int64); !ok || id <= 0 {
		t.Fatalf("expected persisted collision_waiver_id, got %#v", waived["collision_waiver_id"])
	}
}

func TestCheckoutSkipsRemoteCheckerWhenGateIsOff(t *testing.T) {
	svc := leaseServiceWithTask(t, "off", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	called := false
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		called = true
		return nil, errors.New("should not be called")
	}

	got := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if got["ok"] != true {
		t.Fatalf("expected checkout to succeed when gate is off, got %v", got)
	}
	if called {
		t.Fatalf("expected remote collision checker not to run when gate mode is off")
	}
	if _, has := got["remote_collisions"]; has {
		t.Fatalf("expected no remote_collisions when gate mode is off, got %v", got)
	}
}

func TestCheckoutMatchesPlannedGlobsAndNormalizedPathVariants(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/*.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "./src/auth.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					CollisionKind:  "shared_symbol",
					MatchedSymbols: []string{"handle_login"},
				},
			},
		}, nil
	}

	blocked := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blocked["ok"] != false || blocked["code"] != "remote_symbol_collision" {
		t.Fatalf("expected glob+normalized path to block in enforce mode, got %v", blocked)
	}
}

func TestCheckoutUnscopedTaskDoesNotGetFalseCollisionDenial(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", nil)
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "src/unrelated.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					CollisionKind:  "shared_symbol",
				},
			},
		}, nil
	}

	got := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if got["ok"] != true {
		t.Fatalf("unscoped task must not be blocked by unrelated collisions, got %v", got)
	}
}

func TestCheckoutTreatsMissingCollisionKindConservativelyInEnforceMode(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "src/auth.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					// Legacy Waylode server omits collision_kind.
				},
			},
		}, nil
	}

	blocked := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if blocked["ok"] != false || blocked["code"] != "remote_symbol_collision" {
		t.Fatalf("expected legacy collision without collision_kind to block in enforce mode, got %v", blocked)
	}
}

func TestCheckoutSameClientRecoveryPreservesTokenAndSurfacesWarnings(t *testing.T) {
	svc := leaseServiceWithTask(t, "enforce", []dc.PlannedFile{
		{Path: "src/auth.rs", AllowedChange: dc.ChangeModify},
	})
	hasCollision := false
	svc.CollisionChecker = func(_ context.Context, _ string, _ []string) (*devcouncil.RemoteCollisionReport, error) {
		if !hasCollision {
			return &devcouncil.RemoteCollisionReport{}, nil
		}
		return &devcouncil.RemoteCollisionReport{
			RemoteCollisions: []devcouncil.RemoteCollision{
				{
					Path:           "src/auth.rs",
					SpaceID:        "sp_team",
					TeammateHandle: "bob",
					CollisionKind:  "shared_symbol",
					MatchedSymbols: []string{"handle_login"},
				},
			},
		}, nil
	}

	first := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if first["ok"] != true {
		t.Fatalf("initial checkout failed: %v", first)
	}
	hasCollision = true

	retry := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", false)
	if retry["ok"] != true {
		t.Fatalf("same-client lease recovery should succeed despite new remote collision, got %v", retry)
	}
	if retry["lease_token"] != first["lease_token"] {
		t.Fatalf("expected same lease token on recovery, got %v want %v", retry["lease_token"], first["lease_token"])
	}
	collisions, ok := retry["remote_collisions"].([]devcouncil.RemoteCollision)
	if !ok || len(collisions) != 1 || collisions[0].Path != "src/auth.rs" {
		t.Fatalf("expected recovery payload to surface current remote_collisions, got %#v", retry["remote_collisions"])
	}
}
