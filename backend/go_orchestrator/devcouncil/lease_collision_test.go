package devcouncil_test

import (
	"context"
	"encoding/json"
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

	forced := svc.Checkout(context.Background(), "T-SYM", "agent-1", "claude", true)
	if forced["ok"] != true {
		t.Fatalf("expected force=true to override remote_symbol_collision, got %v", forced)
	}
	if _, has := forced["remote_collisions"]; !has {
		t.Fatalf("forced checkout should still surface remote_collisions: %v", forced)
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
